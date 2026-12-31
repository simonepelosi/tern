#!/usr/bin/env bash
# Verifies Tern's Linux (Wayland and X11) clients in a container.
#
#   tools/linux/verify.sh [--wayland-only | --x11-only] [OUT_DIR]
#                                        (default OUT_DIR: target/linux-verify)
#
# On the host it builds the image (tools/linux/Dockerfile) and reruns itself
# inside with the repository at /src and OUT_DIR at /out; the Cargo target
# and registry live in Docker volumes between runs. Inside it:
#   1. builds `tern` (tern) for Linux;
#   2. renders the default goldens and two more headless (`tern shot`,
#      stencil-gfx on lavapipe) into OUT_DIR/headless;
#   3. starts a headless Weston (pixman renderer, --debug for the
#      screenshooter), launches `tern` on it with a control socket, opens a
#      second tab (in the same window's tab strip), closes the first start's
#      sign-in card (`account signed-in`) so its glass shows, shoots the window through
#      the control channel into OUT_DIR/live and the whole compositor with
#      weston-screenshooter into OUT_DIR/weston-*.png: Weston grants no
#      server-side decorations, so the window carries the host's client-side
#      frame (shadow outside, rounded corners) over the desktop pattern its
#      translucent glass shows through. Headless Weston has no seat and
#      activates no window, so the shadow is libadwaita's lighter inactive
#      one;
#   4. clicks the window's own maximize and minimize controls and
#      screenshots the result (OUT_DIR/live/main-maximized.png,
#      OUT_DIR/weston-maximized.png: square, no shadow;
#      OUT_DIR/weston-minimized.png: the bare desktop);
#   4b. relaunches `tern` with OpenGL (llvmpipe, STENCIL_GPU_API=gl) on the
#      same Weston and checks that its window shows the frame it renders:
#      its shot (OUT_DIR/live/main-gl.png) must be found in the compositor
#      screenshot (OUT_DIR/weston-gl.png); PASS or FAIL in
#      OUT_DIR/wayland-gl-check.txt, and a FAIL makes the script exit non-zero;
#   5. writes the logs (build, weston, tern, the window's state, and the
#      decoration, frame and blur requests of the protocol log in
#      wayland.log) to OUT_DIR;
#   6. stops the Wayland run and verifies the X11 client on Xvfb under
#      Openbox (an EWMH window manager), with WAYLAND_DISPLAY unset so the
#      host picks X11 through DISPLAY: the same two-tab scenario (shot
#      OUT_DIR/x11/live/x11-main-window.png, root window OUT_DIR/x11-desktop.png),
#      the window's X properties (x11-xprop.txt, x11-xwininfo.txt) and the
#      window manager's one Tern client (x11-clients.txt), then real
#      X input through XTEST (xdotool): a click and typing into the terminal,
#      a drag of the top bar (_NET_WM_MOVERESIZE move), a drag of the
#      bottom-right edge (resize), a size below Tern's minimum as tiling
#      window managers give, the maximize control (_NET_WM_STATE),
#      CLIPBOARD paste and copy against xclip, the minimize control. Every
#      check writes a PASS or FAIL line to OUT_DIR/x11-checks.txt; the script
#      exits non-zero when one failed, after writing every log.
#
# --wayland-only runs steps 1-5 (the run before the X11 stage existed);
# --x11-only runs the build and step 6.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

if [[ "${1:-}" != "--inside" ]]; then
	stages=all
	dir=
	for arg in "$@"; do
		case "$arg" in
			--wayland-only) stages=wayland ;;
			--x11-only) stages=x11 ;;
			-*)
				echo "usage: $0 [--wayland-only | --x11-only] [OUT_DIR]" >&2
				exit 2
				;;
			*) dir=$arg ;;
		esac
	done
	out=$(mkdir -p "${dir:-$root/target/linux-verify}" && cd "${dir:-$root/target/linux-verify}" && pwd)
	# The image needs only the toolchain file; the repository (and its huge
	# target/) is bind-mounted at run time, never sent as build context.
	tar -C "$root" -c rust-toolchain.toml tools/linux/Dockerfile |
		docker build -f tools/linux/Dockerfile -t stencil-linux -
	exec docker run --rm \
		-v "$root:/src" \
		-v "$out:/out" \
		-v stencil-linux-target:/target \
		-v stencil-linux-registry:/usr/local/cargo/registry \
		-e CARGO_TARGET_DIR=/target \
		stencil-linux /src/tools/linux/verify.sh --inside "$stages"
fi

stages=${2:-all}
out=/out
cd /src
export XDG_RUNTIME_DIR=/tmp/xdg-runtime
export HOME=/tmp/home
mkdir -p "$HOME" "$out/headless" "$out/live"
mkdir -p -m 0700 "$XDG_RUNTIME_DIR"

echo "== build"
cargo build -p tern --bin tern 2>&1 | tee "$out/build.log"
tern="${CARGO_TARGET_DIR:-/src/target}/debug/tern"

# shellcheck source=tools/smoke/display.sh
source "$root/tools/smoke/display.sh"
x11_running=0
wayland_failed=0
# Stops the windows, their pane daemon and whatever server they ran on.
stop_tern() {
	pkill -f "$tern --control" 2>/dev/null || true
	pkill -f "tern daemon" 2>/dev/null || true
	for _ in $(seq 50); do
		pgrep -f "$tern --control|tern daemon" >/dev/null || break
		sleep 0.1
	done
}
cleanup() {
	# A command the X11 stage did not expect to fail (the window or the
	# X server gone) ended the script mid-stage.
	if ((x11_running)); then
		echo "FAIL x11 stage aborted (tern-x11.log)" | tee -a "$checks"
		tail -n 40 "$out/tern-x11.log" 2>/dev/null || true
	fi
	stop_tern
	pkill -x xclip 2>/dev/null || true
	stop_displays
}
trap cleanup EXIT

if [[ "$stages" != x11 ]]; then
echo "== headless goldens"
"$tern" shot --out "$out/headless"
"$tern" shot --out "$out/headless" app/tern/goldens/blocks.txt app/tern/goldens/deck.txt

echo "== weston"
start_weston "$out/weston.log" --debug

echo "== tern on weston"
# The protocol log (stderr) keeps only the window-management requests and
# events; everything else goes to tern.log.
WAYLAND_DEBUG=1 "$tern" --control /tmp/tern.sock --out "$out/live" 2> >(
	grep --line-buffered -E 'decoration|set_window_geometry|subsurface|set_input_region|background_effect|xdg_toplevel#[0-9]+\.configure' \
		>"$out/wayland.log"
) >"$out/tern.log" &
for _ in $(seq 300); do
	[[ -S /tmp/tern.sock ]] && break
	sleep 0.1
done
[[ -S /tmp/tern.sock ]] || { echo "tern did not open its control socket"; cat "$out/tern.log"; exit 1; }

cat >/tmp/two-tabs.txt <<'EOF'
ready
tab new
wait 2000
account signed-in
wait 500
ready
shot main-window
state
EOF
"$tern" ctl --control /tmp/tern.sock --file /tmp/two-tabs.txt | tee "$out/state.jsonl"
sleep 1

shooter=$(command -v weston-screenshooter || find /usr -name weston-screenshooter -type f -perm -u+x 2>/dev/null | head -n 1)
# Whole-compositor screenshot named `weston-<label>.png`.
screenshot() {
	(cd "$out" && "$shooter")
	for shot in "$out"/wayland-screenshot-*.png; do
		[[ -e "$shot" ]] && mv "$shot" "$out/weston-$1.png"
	done
}

echo "== compositor screenshot"
screenshot two-tabs

# Weston grants no server-side decorations, so the window draws its own
# controls. Its headless backend has no seat, and Wayland moves windows only
# on a real press's serial, so a drag cannot be injected: the controls are
# exercised by clicking them through the control channel instead.
echo "== client-side decorations"
cat >/tmp/csd.txt <<'EOF'
state
shot main-csd
click .csd-max
wait 1500
shot main-maximized
EOF
"$tern" ctl --control /tmp/tern.sock --file /tmp/csd.txt | tee "$out/csd.jsonl"
screenshot maximized
cat >/tmp/minimize.txt <<'EOF'
click .csd-min
wait 1000
EOF
"$tern" ctl --control /tmp/tern.sock --file /tmp/minimize.txt | tee -a "$out/csd.jsonl"
screenshot minimized
stop_tern

# OpenGL (llvmpipe) on the same compositor: the window must show what it
# renders, which its control-channel shot proves (a context first made
# current without a surface once drew into the front buffer, which a Wayland
# window never shows: garbage on llvmpipe, transparent on Intel). The shot's
# top-left quarter (tab strip, prompt and glass) is searched for in the
# compositor screenshot at an eighth of the size: the window keeps the size
# and placement the earlier steps left, so it can run off the output's right
# and bottom edges, but Weston keeps its top-left corner on it. The window
# scores an RMSE near 0.02, garbage or an empty window above 0.25.
echo "== tern on weston with OpenGL"
STENCIL_GPU_API=gl "$tern" --control /tmp/tern-gl.sock --out "$out/live" >"$out/tern-gl.log" 2>&1 &
for _ in $(seq 300); do
	[[ -S /tmp/tern-gl.sock ]] && break
	sleep 0.1
done
[[ -S /tmp/tern-gl.sock ]] || { echo "tern (OpenGL) did not open its control socket"; cat "$out/tern-gl.log"; exit 1; }
cat >/tmp/gl.txt <<'EOF'
ready
wait 1500
ready
shot main-gl
EOF
"$tern" ctl --control /tmp/tern-gl.sock --file /tmp/gl.txt | tee "$out/gl.jsonl"
sleep 1
screenshot gl
gl_png=$(grep -o '"png":"[^"]*"' "$out/gl.jsonl" | tail -n 1 | cut -d'"' -f4)
convert "$out/weston-gl.png" -resize 12.5% /tmp/gl-desktop.png
convert "$gl_png" -crop 50%x50%+0+0 +repage -resize 12.5% /tmp/gl-window.png
gl_rmse=$(compare -metric RMSE -subimage-search /tmp/gl-desktop.png /tmp/gl-window.png null: 2>&1 |
	sed -nE 's/.*\(([0-9.e-]+)\).*/\1/p' || true)
if [[ -n "$gl_rmse" ]] && awk -v e="$gl_rmse" 'BEGIN { exit !(e < 0.08) }'; then
	echo "PASS opengl window shows its frame (rmse $gl_rmse)" | tee "$out/wayland-gl-check.txt"
else
	echo "FAIL opengl window shows its frame (rmse ${gl_rmse:-none}; weston-gl.png)" | tee "$out/wayland-gl-check.txt"
	wayland_failed=1
fi

# The X11 run gets a fresh window and pane daemon, with no Wayland server
# left to pick.
echo "== stop the wayland run"
stop_tern
kill "$weston_pid" 2>/dev/null || true
wait "$weston_pid" 2>/dev/null || true
weston_pid=
unset WAYLAND_DISPLAY
fi

# ---------------------------------------------------------------- X11
# The stage's helpers. Geometry is in root-window pixels; the control
# channel's rects are viewport px, which `at` scales by the document scale
# from `stats` and offsets by the window's client origin.
x11_sock=/tmp/tern-x11.sock
checks="$out/x11-checks.txt"
x11_failed=0
pass() { echo "PASS $*" | tee -a "$checks"; }
fail() {
	echo "FAIL $*" | tee -a "$checks"
	x11_failed=$((x11_failed + 1))
}
# `check NAME COMMAND...`: PASS when COMMAND succeeds, else FAIL.
check() {
	local name=$1
	shift
	if "$@"; then pass "$name"; else fail "$name"; fi
}
ctl() { "$tern" ctl --control "$x11_sock" "$@"; }
# A control command whose reply only goes to the log.
ctl_log() { ctl "$@" >>"$out/x11-ctl.log"; }
# `near A B TOL`: |A - B| <= TOL.
near() { (($1 - $2 <= $3 && $2 - $1 <= $3)); }
# `geometry WIN`: "X Y W H" of the window's client area on the root window.
geometry() {
	xwininfo -id "$1" | awk '
		/Absolute upper-left X:/ { x = $NF }
		/Absolute upper-left Y:/ { y = $NF }
		/^ *Width:/ { w = $NF }
		/^ *Height:/ { h = $NF }
		END { print x, y, w, h }'
}
# `rect SELECTOR`: "X Y W H" (viewport px) of its first visible match.
rect() { ctl tree "$1" | jq -r '.nodes[0].rect // empty | map(floor) | map(tostring) | join(" ")'; }
# `at VX VY`: the root position of the window's viewport point (VX, VY).
at() {
	awk -v x="$1" -v y="$2" -v s="$scale" -v ox="$wx" -v oy="$wy" \
		'BEGIN { printf "%d %d\n", ox + x * s, oy + y * s }'
}
# `drag X1 Y1 X2 Y2`: press button 1 at (X1, Y1), move to (X2, Y2) in ten
# steps (the window manager takes over a move or resize after the press),
# release.
drag() {
	local x1=$1 y1=$2 x2=$3 y2=$4 i
	xdotool mousemove "$x1" "$y1"
	sleep 0.3
	xdotool mousedown 1
	sleep 0.3
	for i in $(seq 10); do
		xdotool mousemove "$((x1 + (x2 - x1) * i / 10))" "$((y1 + (y2 - y1) * i / 10))"
		sleep 0.05
	done
	sleep 0.3
	xdotool mouseup 1
	sleep 1
}
# Clicks the middle of the focused pane.
click_pane() {
	local px py pw ph cx cy
	read -r wx wy _ _ < <(geometry "$win")
	read -r px py pw ph < <(rect .tn-pane.on) || true
	if [[ -n "${ph:-}" ]]; then
		read -r cx cy < <(at "$((px + pw / 2))" "$((py + ph / 2))")
	else
		read -r _ _ ww wh < <(geometry "$win")
		cx=$((wx + ww / 2)) cy=$((wy + wh / 2))
	fi
	xdotool mousemove "$cx" "$cy" click 1
	sleep 0.5
}
# `wm_state_has ATOM...`: the window's _NET_WM_STATE lists every ATOM.
wm_state_has() {
	local state atom
	state=$(xprop -id "$win" _NET_WM_STATE)
	for atom in "$@"; do
		[[ "$state" == *"$atom"* ]] || return 1
	done
}
# `ran LINE`: the focused pane's last command becomes LINE (shell
# integration reports it once Return ran it), within 10 s.
ran() {
	for _ in $(seq 50); do
		[[ "$(ctl state | jq -r '.focused.last.line // empty')" == "$1" ]] && return 0
		sleep 0.2
	done
	return 1
}
# Whether Tern's viewport (device px) is the window's size.
viewport_fits() {
	local vw vh
	read -r vw vh < <(ctl stats | jq -r '.viewport | "\(.[0] * .[2] | round) \(.[1] * .[2] | round)"')
	near "$vw" "$1" 2 && near "$vh" "$2" 2
}
moved() { near "$((x1 - x0))" 200 16 && near "$((y1 - y0))" 120 16 && ((w1 == w0 && h1 == h0)); }
resized() {
	near "$((w1 - w0))" -150 24 && near "$((h1 - h0))" -100 24 &&
		near "$((x1 - x0))" 150 24 && near "$((y1 - y0))" 100 24
}
# Whether the window manager manages exactly one so.stencil.tern window
# (_NET_CLIENT_LIST, what window switchers and taskbars list): the open
# window, not the tray helper's hidden one.
one_client() {
	local n=0 id
	for id in $(xprop -root _NET_CLIENT_LIST | grep -o '0x[0-9a-f]*'); do
		if xprop -id "$id" WM_CLASS 2>/dev/null | grep -q '"so\.stencil\.tern"'; then
			n=$((n + 1))
		fi
	done
	echo "so.stencil.tern windows in _NET_CLIENT_LIST: $n" | tee -a "$out/x11-clients.txt"
	((n == 1))
}
below_minimum() { ((w1 == 500 && h1 == 300)); }
maximized() { wm_state_has _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ; }
not_maximized() { ! maximized; }
fills_screen() { ((x1 == 0 && y1 == 0 && w1 == 1920 && h1 == 1200)); }
copied() { [[ -n "$clip" && "$clip" == *x11-ok* && "$clip" != x11-paste ]]; }
window_closed() { ! xwininfo -id "$1" >/dev/null 2>&1; }
geometry_is() { [[ $(geometry "$1") == "$2" ]]; }

# Closing through Tern's title bar must save the new origin before detaching.
reopens_at_closed_place() {
	local win=$1 before after reopened
	timeout 5 xdotool windowactivate --sync "$win" || return 1
	if maximized; then
		ctl_log click .csd-max && wait_display not_maximized || return 1
	fi
	timeout 5 xdotool windowmove --sync -- "$win" -120 76 || return 1
	before=$(geometry "$win") || return 1
	[[ "$before" == "-120 76 "* ]] || return 1
	ctl_log click .csd-close || return 1
	wait_display window_closed "$win" || return 1

	local x11_sock="${x11_sock%.sock}-reopen.sock"
	rm -f "$x11_sock"
	"$tern" --control "$x11_sock" --out "$out/x11" >"$out/tern-x11-reopen.log" 2>&1 &
	reopened=$(timeout 10 xdotool search --sync --onlyvisible --all --pid "$!" --class '^so\.stencil\.tern$') || return 1
	# A late welcome can still place the window after it shows.
	wait_display geometry_is "$reopened" "$before"
	after=$(geometry "$reopened") || return 1
	printf 'closed at: %s\nreopened at: %s\n' "$before" "$after" >"$out/x11-reopen.txt"
	[[ "$after" == "$before" ]]
}

x11_stage() {
	local gx gy gh x bar_y grab_x seg sx sy ex ey px py pw ph a b c d sel clip
	local x0 y0 w0 h0 x1 y1 w1 h1
	local bar_re='(#tabbar|\.tb-in|\.tb-sp|#tn-band)'
	x11_running=1
	mkdir -p "$out/x11"
	: >"$checks"
	: >"$out/x11-ctl.log"

	echo "== xvfb"
	if ! start_xvfb "$out/xvfb.log"; then
		fail "xvfb: :99 answers (xvfb.log)"
		return
	fi
	xdpyinfo >"$out/x11-xdpyinfo.txt"
	pass "xvfb: :99 answers"

	# Openbox draws no frame for a window whose _MOTIF_WM_HINTS ask for no
	# decorations, and moves or resizes one on _NET_WM_MOVERESIZE.
	echo "== openbox"
	check "openbox: manages the screen (_NET_SUPPORTING_WM_CHECK)" start_openbox "$out/openbox.log"

	echo "== tern on x11"
	rm -f "$x11_sock"
	STENCIL_LOG=info,stencil_platform=debug \
		"$tern" --control "$x11_sock" --out "$out/x11" >"$out/tern-x11.log" 2>&1 &
	for _ in $(seq 300); do
		[[ -S "$x11_sock" ]] && break
		sleep 0.1
	done
	if [[ ! -S "$x11_sock" ]]; then
		fail "tern: opens its control socket on X11 (tern-x11.log)"
		echo "tern did not open its control socket on X11"
		cat "$out/tern-x11.log"
		return
	fi
	pass "tern: opens its control socket on X11"

	cat >/tmp/x11-two-tabs.txt <<'EOF'
ready
tab new
wait 2000
account signed-in
wait 500
ready
shot x11-main-window
state
EOF
	if ctl --file /tmp/x11-two-tabs.txt | tee "$out/x11-state.jsonl"; then
		pass "scenario: two tabs, signed in, shot"
	else
		fail "scenario: two tabs, signed in, shot (x11-state.jsonl)"
	fi
	check "shot: x11/live/x11-main-window.png" test -s "$out/x11/live/x11-main-window.png"
	sleep 1
	import -window root "$out/x11-desktop.png"
	check "screenshot: x11-desktop.png (root window)" test -s "$out/x11-desktop.png"

	# The window: WM_CLASS is the app id (`so.stencil.tern`).
	win=
	for _ in $(seq 100); do
		win=$(xdotool search --onlyvisible --class '^so\.stencil\.tern$' 2>/dev/null | head -n 1) || true
		[[ -n "$win" ]] && break
		sleep 0.1
	done
	xwininfo -root -tree >"$out/x11-tree.txt"
	if [[ -z "$win" ]]; then
		fail "window: a viewable window of WM_CLASS so.stencil.tern (x11-tree.txt)"
		return
	fi
	pass "window: a viewable window of WM_CLASS so.stencil.tern ($win)"

	echo "== x11 properties"
	xprop -id "$win" >"$out/x11-xprop.txt"
	xwininfo -id "$win" >"$out/x11-xwininfo.txt"
	check "xprop: WM_CLASS names so.stencil.tern" \
		grep -q '^WM_CLASS(STRING) = .*"so\.stencil\.tern"' "$out/x11-xprop.txt"
	check "xprop: _NET_WM_NAME is set" grep -q '^_NET_WM_NAME(UTF8_STRING) = ".' "$out/x11-xprop.txt"
	check "xprop: _MOTIF_WM_HINTS is set" grep -q '^_MOTIF_WM_HINTS(' "$out/x11-xprop.txt"
	check "xprop: no window manager frame (_NET_FRAME_EXTENTS 0, 0, 0, 0)" \
		grep -q '^_NET_FRAME_EXTENTS(CARDINAL) = 0, 0, 0, 0$' "$out/x11-xprop.txt"
	{
		xprop -root _NET_CLIENT_LIST
		xwininfo -root -tree | grep -i 'so\.stencil\.tern' || true
	} >"$out/x11-clients.txt"
	check "switcher: the window manager lists one Tern window (x11-clients.txt)" one_client
	scale=$(ctl stats | jq -r '.viewport[2]') || scale=1
	read -r wx wy ww wh < <(geometry "$win")
	echo "start: $wx,$wy ${ww}x$wh (scale $scale)" | tee "$out/x11-geometry.txt"
	check "viewport: Tern's viewport is the window's size" viewport_fits "$ww" "$wh"

	echo "== x11 typing"
	click_pane
	check "focus: a click gives the window the X input focus" test "$(xdotool getwindowfocus)" = "$win"
	xdotool type --delay 40 'echo x11-ok'
	xdotool key Return
	check 'typing: the pane shows "x11-ok"' ctl_log 'expect "x11-ok"'
	check "typing: Return runs 'echo x11-ok'" ran 'echo x11-ok'
	ctl_log shot x11-typed
	check "shot: x11/live/x11-typed.png" test -s "$out/x11/live/x11-typed.png"

	# A free spot of the top bar (its drag region, not a tab or button),
	# left of the window controls, on their middle line.
	echo "== x11 move"
	read -r gx gy _ gh < <(rect .csd-ctl) || true
	grab_x=
	if [[ -n "${gh:-}" ]]; then
		bar_y=$((gy + gh / 2))
		for ((x = gx - 24; x > 40; x -= 32)); do
			seg=$(ctl pick "$x" "$bar_y" | jq -r '.path // "" | split(">") | last') || true
			if [[ "$seg" != button* && "$seg" =~ $bar_re ]]; then
				grab_x=$x
				break
			fi
		done
	fi
	if [[ -z "$grab_x" ]]; then
		fail "move: a free top bar spot left of .csd-ctl (control channel pick)"
	else
		read -r x0 y0 w0 h0 < <(geometry "$win")
		wx=$x0 wy=$y0
		read -r sx sy < <(at "$grab_x" "$bar_y")
		drag "$sx" "$sy" "$((sx + 200))" "$((sy + 120))"
		read -r x1 y1 w1 h1 < <(geometry "$win")
		echo "move from ($sx, $sy): $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1" | tee -a "$out/x11-geometry.txt"
		check "move: dragging the top bar moves the window by (200, 120)" moved
	fi

	# The top-left corner, 3 px in: the host resizes from the window's
	# edges (the moved window's bottom-right corner may lie off screen).
	echo "== x11 resize"
	read -r x0 y0 w0 h0 < <(geometry "$win")
	ex=$((x0 + 3)) ey=$((y0 + 3))
	drag "$ex" "$ey" "$((ex + 150))" "$((ey + 100))"
	read -r x1 y1 w1 h1 < <(geometry "$win")
	echo "resize from ($ex, $ey): $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1" | tee -a "$out/x11-geometry.txt"
	check "resize: dragging the top-left corner shrinks the window by (150, 100)" resized
	check "resize: Tern's viewport follows the window's size" viewport_fits "$w1" "$h1"
	ctl_log shot x11-resized || true

	# Tiling window managers size windows past WM_NORMAL_HINTS: without the
	# hints Openbox gives the window less than Tern's minimum size, and Tern
	# draws at the size the window has.
	echo "== x11 below the minimum size"
	read -r x0 y0 w0 h0 < <(geometry "$win")
	xprop -id "$win" -remove WM_NORMAL_HINTS
	xdotool windowsize "$win" 500 300
	sleep 1.5
	read -r x1 y1 w1 h1 < <(geometry "$win")
	echo "below the minimum: $x0,$y0 ${w0}x$h0 -> $x1,$y1 ${w1}x$h1" | tee -a "$out/x11-geometry.txt"
	check "tiled: the window manager makes the window 500x300, below Tern's minimum" below_minimum
	check "tiled: Tern's viewport is the window's size below its minimum" viewport_fits "$w1" "$h1"
	ctl_log shot x11-below-minimum || true
	import -window root "$out/x11-desktop-below-minimum.png"
	xdotool windowsize "$win" "$w0" "$h0"
	sleep 1

	echo "== x11 maximize"
	{
		echo "before:"
		xprop -id "$win" _NET_WM_STATE
	} >"$out/x11-wm-state.txt"
	check "maximize: not maximized before" not_maximized
	cat >/tmp/x11-max.txt <<'EOF'
click .csd-max
wait 1500
shot x11-maximized
EOF
	check "maximize: .csd-max click (control channel)" ctl_log --file /tmp/x11-max.txt
	{
		echo "after .csd-max:"
		xprop -id "$win" _NET_WM_STATE
	} >>"$out/x11-wm-state.txt"
	xprop -id "$win" >"$out/x11-xprop-maximized.txt"
	read -r x1 y1 w1 h1 < <(geometry "$win")
	echo "maximized: $x1,$y1 ${w1}x$h1" | tee -a "$out/x11-geometry.txt"
	check "maximize: _NET_WM_STATE gains MAXIMIZED_VERT and MAXIMIZED_HORZ" maximized
	check "maximize: the window fills the 1920x1200 screen" fills_screen
	import -window root "$out/x11-desktop-maximized.png"

	# xclip owns CLIPBOARD (in the background) until Tern's copy takes it.
	echo "== x11 clipboard"
	printf x11-paste | xclip -selection clipboard -i
	click_pane
	xdotool key ctrl+shift+v
	check 'paste: Ctrl+Shift+V pastes the CLIPBOARD ("x11-paste")' ctl_log 'expect "x11-paste"'
	xdotool key ctrl+u
	# Select the pane's text: from its bottom-right corner up to its top-left
	# one (the grid clamps both ends to its cells).
	read -r wx wy _ _ < <(geometry "$win")
	read -r px py pw ph < <(rect .tn-pane.on) || true
	if [[ -n "${ph:-}" ]]; then
		read -r a b < <(at "$((px + pw - 12))" "$((py + ph - 12))")
		read -r c d < <(at "$((px + 4))" "$((py + 4))")
		drag "$a" "$b" "$c" "$d"
	fi
	sel=$(ctl state | jq -r '.focused.selection // empty') || true
	printf '%s\n' "$sel" >"$out/x11-selection.txt"
	check "copy: dragging over the pane selects its text (x11-selection.txt)" grep -q x11-ok "$out/x11-selection.txt"
	xdotool key ctrl+shift+c
	sleep 0.5
	clip=$(xclip -o -selection clipboard 2>/dev/null) || true
	printf '%s\n' "$clip" >"$out/x11-clipboard.txt"
	check "copy: Ctrl+Shift+C puts the selection on CLIPBOARD (xclip -o, x11-clipboard.txt)" copied

	echo "== x11 minimize"
	check "minimize: .csd-min click (control channel)" ctl_log click .csd-min
	sleep 1.5
	{
		echo "after .csd-min:"
		xprop -id "$win" _NET_WM_STATE
	} >>"$out/x11-wm-state.txt"
	check "minimize: _NET_WM_STATE gains HIDDEN" wm_state_has _NET_WM_STATE_HIDDEN
	import -window root "$out/x11-desktop-minimized.png"

	echo "== x11 close and reopen"
	check "close: the window reopens at its last size and position (x11-reopen.txt)" \
		reopens_at_closed_place "$win"
}

if [[ "$stages" != wayland ]]; then
	x11_stage
	x11_running=0
	xwininfo -root -tree >"$out/x11-tree-end.txt" 2>&1 || true
	echo "== x11 checks ($out/x11-checks.txt)"
	cat "$checks"
fi

echo "== done: $out"
ls -R "$out" | head -n 80 || true
if ((wayland_failed > 0)); then
	cat "$out/wayland-gl-check.txt"
fi
if ((x11_failed > 0)); then
	echo "$x11_failed X11 check(s) failed"
fi
if ((wayland_failed + x11_failed > 0)); then
	exit 1
fi
