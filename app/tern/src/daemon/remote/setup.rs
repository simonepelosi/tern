//! Setting a machine up to be reached from Tern, over the system's `ssh`
//! (which brings `~/.ssh/config`, the agent, `ProxyJump` and `ssh`'s own
//! `known_hosts` along): `tern remote setup DESTINATION` and the Add remote
//! host dialog.
//!
//! A [`Setup`] runs on its own thread and reports each [`SetupStep`]:
//! 1. **Login**: `ssh -G` names the host `ssh` reaches, then `ssh` logs in. On
//!    Unix that login is a control master, its socket in a private temporary
//!    folder, which every later command rides: a password or a new host key is
//!    asked about once. Without a terminal (the window) `ssh` runs with
//!    `BatchMode=yes`, and what it would have asked fails saying so
//!    ([`SetupEvent::Failed`]'s `needs_terminal`).
//! 2. **Inspect**: one `sh` script reports the system, the CPU, the C library,
//!    a `tern` there and whether it runs, a Tern service already running, and
//!    the tools the next steps use. That names the build target. A Windows host
//!    (no `/bin/sh`, or a `uname` that says so) gets a PowerShell script
//!    instead, answering the same.
//! 3. **Install**, unless a `tern` there has what setting up takes (an older
//!    one, the system's included, is left as it is): the build service's newest
//!    build of that target (or Send to cloud's matching Linux architecture
//!    override), which the host downloads with `curl` or `wget` and checks, or
//!    else this machine downloads, checks and sends through `ssh`; unpacked
//!    into `~/.local/share/tern/build` and linked as `~/.local/bin/tern`. Never
//!    `sudo`. On macOS the zip's `Tern.app` (unzipped with `ditto`, which keeps
//!    its signature) replaces `~/Applications/Tern.app` by a rename, and
//!    `~/.local/bin/tern` links to its executable; later steps run the bundle's
//!    `Contents/MacOS/tern`. On Windows it goes where the installer puts Tern
//!    and the updater keeps it, `%LOCALAPPDATA%\Programs\Tern`, an entry in use
//!    set aside as `.<name>.old-<stamp>` as the updater does.
//! 4. **Service**: this device's key ([`crate::device`]) goes into the
//!    service's authorized keys file once. Unless Tern already serves there,
//!    `tern remote install --user` and systemd (lingering, so the service
//!    outlives the login; a login over `ssh` without a logind session reaches
//!    the lingering manager at `/run/user/<uid>`) or launchd start one. On
//!    macOS `--start` moves an older login agent to the user's background
//!    domain, so logging out of the desktop doesn't stop it. With neither
//!    manager, `tern remote serve --user` runs detached until the next reboot.
//!    Logged in as root, that is root's own service, serving root alone. A
//!    system service holds the port, so then nothing is started. On Windows the
//!    key goes into `%USERPROFILE%\.ssh\authorized_keys`, and `tern remote
//!    install --user` starts the user service (detached from the `ssh` session,
//!    whose processes end with it) and has it start at every sign-in. `tern
//!    remote host-key` says the service's key.
//! 5. **Route**: that key, learned over SSH, is pinned for its endpoint id. UDP
//!    8376 is probed at once on the host name `ssh` connects to (unless a
//!    `ProxyCommand` or `ProxyJump` carries `ssh`: the name is then the
//!    proxy's) and on the host's own addresses, those this machine reaches over
//!    Tailscale or Cloudflare Mesh first, then private ones; the first, in that
//!    order, that answers with that key is the way there and pinned too, else
//!    the endpoint id through the relay is. No trust prompt follows. A system
//!    service's key is root's: then the first address that answers is taken,
//!    nothing is pinned, and the first connection asks as usual.
//!
//! Remote scripts are POSIX `sh` fed to `/bin/sh -s` (whatever the login
//! shell), their values quoted into the script; they answer in `@key=value`
//! lines, so what a login shell's startup files print is ignored. Windows
//! scripts are PowerShell fed the same way: the command `ssh` runs (in
//! `cmd.exe` or PowerShell, whichever is the server's shell) is Windows
//! PowerShell with an encoded bootstrap ([`bootstrap`]) that reads the
//! script's length in bytes from standard input, so neither shell's
//! quoting nor `cmd.exe`'s line limit applies.

use std::{
	env,
	fmt::Write as _,
	fs::{self, File},
	io::{self, BufRead as _, BufReader, IsTerminal as _, Read, Write as _},
	net::{IpAddr, SocketAddr},
	path::{Path, PathBuf},
	process::{Child, Command, ExitCode, ExitStatus, Stdio},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use flume::{Receiver, RecvTimeoutError};
use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stencil_encoding::{
	base64::{Engine as _, STANDARD},
	hex,
};
use stencil_net::{Interfaces, pins::KnownHosts};
use stencil_window::grammar::Grammar;

use super::{
	DEFAULT_PORT, HostSpec,
	client::{self, ConnectError, Options},
};
use crate::{
	cloud::job::{
		BUILD_SHA256_ARM64_ENV, BUILD_SHA256_X86_64_ENV, BUILD_URL_ARM64_ENV, BUILD_URL_X86_64_ENV,
		overridden,
	},
	daemon::remote::boot::Build,
	service, update,
};

/// `ssh`'s `ConnectTimeout`: how long reaching the host may take.
const CONNECT_TIMEOUT: &str = "ConnectTimeout=10";

/// How long a login without a terminal may take, a security key's touch or
/// an agent's confirmation included.
const LOGIN_LIMIT: Duration = Duration::from_secs(60);

/// How long `ssh` may take to exit, and then its standard error to close,
/// once its command said it ended.
const END_GRACE: Duration = Duration::from_secs(2);

/// How often a waiting login looks at the master and the cancel flag.
const TICK: Duration = Duration::from_millis(50);

/// The command a login without a control master runs: it does nothing and
/// succeeds in POSIX shells, `cmd.exe` and PowerShell (Windows has no
/// `true`).
const LOGIN_PROBE: &str = "exit 0";

/// How long one probe of the host's UDP port waits for an answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long probes go on while the host does not answer: a service just
/// started binds its port within moments.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

/// The most bytes a Tern archive this machine downloads may have.
const ARCHIVE_LIMIT: u64 = 1 << 30;

/// The archive this machine sends, in the remote home until the install
/// script moves it.
const STAGED: &str = ".tern-setup.archive";

/// The install script's exit status when the host could not download the
/// archive (this machine then sends it).
const FETCH_FAILED: i32 = 3;

/// The usage line.
fn usage() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("daemon.remote_setup.usage")
}

/// Reports what the host is and has, as `@key=value` lines. A `tern`
/// counts (`@tern`, `@version`) only when it answers `--version` within 5 s
/// (an old build opens a window instead) and has `tern remote host-key` and
/// `tern remote install --user` (as root, `tern remote host-key --user` too:
/// a Tern that serves root its own service). A Mac needing its background
/// job installed must also support `remote install --user --start`. The first
/// other one found is `@stale`. It looks on `PATH`, in `~/.local/bin`,
/// `/usr/local/bin`, then (macOS) in `/Applications/Tern.app` and
/// `~/Applications/Tern.app`.
const INSPECT: &str = r#"set -u
bounded() {
	if command -v timeout >/dev/null 2>&1; then
		timeout 5 "$@"
	else
		"$@" &
		pid=$!
		(sleep 5; kill "$pid") >/dev/null 2>&1 &
		killer=$!
		wait "$pid"
		kill "$killer" 2>/dev/null
	fi
}
capable() {
	if [ "$(id -u)" = 0 ]; then
		usage='^usage: tern remote host-key \[--user'
	else
		usage='^usage: tern remote host-key'
	fi
	bounded "$1" remote host-key --setup-probe 2>&1 | grep -q "$usage" \
		&& bounded "$1" remote install --setup-probe 2>&1 | grep -q -- "$install_option"
}
main() {
	os=$(uname -s 2>/dev/null)
	echo "@os=$os"
	echo "@arch=$(uname -m 2>/dev/null)"
	libc=gnu
	if [ "$os" = Linux ]; then
		if ldd --version 2>&1 | grep -qi musl; then
			libc=musl
		elif ! command -v ldd >/dev/null 2>&1 && ls /lib/ld-musl-* >/dev/null 2>&1; then
			libc=musl
		fi
	fi
	echo "@libc=$libc"
	echo "@user=$(id -un 2>/dev/null)"
	service=none
	if [ "$os" = Darwin ]; then
		if [ -e /Library/LaunchDaemons/so.stencil.tern.remote.plist ]; then
			service=system
		elif launchctl print "user/$(id -u)/so.stencil.tern.remote" >/dev/null 2>&1; then
			service=user
		elif launchctl print "gui/$(id -u)/so.stencil.tern.remote" >/dev/null 2>&1; then
			service=gui
		fi
	elif command -v systemctl >/dev/null 2>&1; then
		# Without a logind session (some ssh setups) only a lingering user
		# manager answers, and only at its runtime directory.
		if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
			export XDG_RUNTIME_DIR="/run/user/$(id -u)"
		fi
		if systemctl is-active --quiet tern-remote.service 2>/dev/null; then
			service=system
		elif systemctl --user is-active --quiet tern-remote.service 2>/dev/null; then
			service=user
		fi
		if systemctl --user show-environment >/dev/null 2>&1; then
			echo "@systemd=1"
		elif [ -d /run/systemd/system ] && command -v loginctl >/dev/null 2>&1; then
			echo "@logind=1"
		fi
	fi
	if [ "$service" = none ] && pgrep -u "$(id -u)" -f 'remote serve' >/dev/null 2>&1; then
		service=process
	fi
	echo "@service=$service"
	install_option=--user
	if [ "$os" = Darwin ] && { [ "$service" = none ] || [ "$service" = gui ]; }; then
		install_option=--start
	fi
	seen=
	stale=
	# macOS: also the app as its disk image installs it, then as setup does.
	exe=Tern.app/Contents/MacOS/tern
	for tern in "$(command -v tern 2>/dev/null)" "$HOME/.local/bin/tern" /usr/local/bin/tern \
		"/Applications/$exe" "$HOME/Applications/$exe"; do
		[ -n "$tern" ] && [ -x "$tern" ] || continue
		case " $seen " in *" $tern "*) continue ;; esac
		seen="$seen $tern"
		version=$(bounded "$tern" --version 2>/dev/null </dev/null | head -n 1)
		case $version in
		"tern "*)
			if capable "$tern"; then
				echo "@tern=$tern"
				echo "@version=$version"
				stale=
				break
			fi
			;;
		esac
		[ -n "$stale" ] || stale=$tern
	done
	if [ -n "$stale" ]; then
		echo "@stale=$stale"
	fi
	if command -v loginctl >/dev/null 2>&1; then
		echo "@linger=$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)"
	fi
	addrs=$(hostname -I 2>/dev/null)
	if [ -z "$addrs" ] && command -v ip >/dev/null 2>&1; then
		addrs=$(ip -o addr show 2>/dev/null | awk '{ split($4, a, "/"); print a[1] }')
	fi
	if [ -z "$addrs" ] && command -v ifconfig >/dev/null 2>&1; then
		addrs=$(ifconfig 2>/dev/null | awk '$1 == "inet" || $1 == "inet6" { print $2 }')
	fi
	for addr in $addrs; do
		echo "@addr=$addr"
	done
	for tool in curl wget; do
		if command -v "$tool" >/dev/null 2>&1; then
			echo "@fetch=$tool"
			break
		fi
	done
	for tool in sha256sum shasum; do
		if command -v "$tool" >/dev/null 2>&1; then
			echo "@hasher=$tool"
			break
		fi
	done
}
main </dev/null
"#;

/// Downloads `$url` (or takes the archive this machine sent) and checks its
/// SHA-256 `$sum`. On Linux it unpacks the tarball's `tern/tern` into
/// `~/.local/share/tern/build` and answers `~/.local/bin/tern`, linked to
/// it; on macOS it unzips the zip's `Tern.app` with `ditto` (keeping its
/// signature) beside `~/Applications/Tern.app`, renames it into place and
/// answers its `Contents/MacOS/tern` (`~/.local/bin/tern` links to it too).
const INSTALL: &str = r#"set -u
fail() {
	echo "@error=$1"
	exit "${2:-1}"
}
linux() {
	tar -xzf "$archive" -C "$work" || fail "Couldn't unpack the Tern tarball"
	[ -x "$work/tern/tern" ] || fail "The archive has no executable tern/tern"
	rm -rf "$dest/build.old"
	if [ -e "$dest/build" ]; then
		mv "$dest/build" "$dest/build.old" || fail "Couldn't move the old build aside"
	fi
	mv "$work/tern" "$dest/build" || fail "Couldn't move Tern into $dest/build"
	rm -rf "$dest/build.old"
	ln -sfn "$dest/build/tern" "$bin/tern" || fail "Couldn't link $bin/tern"
	tern="$bin/tern"
}
macos() {
	ditto -x -k "$archive" "$work" || fail "Couldn't unzip the Tern archive (ditto -x -k)"
	exe=Tern.app/Contents/MacOS/tern
	[ -x "$work/$exe" ] || fail "The archive has no executable $exe"
	app="$dest/Tern.app"
	old="$dest/.Tern.app.old-$$"
	if [ -e "$app" ]; then
		mv "$app" "$old" || fail "Couldn't move the old $app aside"
	fi
	if ! mv "$work/Tern.app" "$app"; then
		[ -e "$old" ] && mv "$old" "$app"
		fail "Couldn't move Tern.app into $dest"
	fi
	rm -rf "$old"
	ln -sfn "$dest/$exe" "$bin/tern" || fail "Couldn't link $bin/tern"
	tern="$dest/$exe"
}
main() {
	os=$(uname -s)
	if [ "$os" = Darwin ]; then
		dest="$HOME/Applications"
	else
		dest="$HOME/.local/share/tern"
	fi
	bin="$HOME/.local/bin"
	mkdir -p "$dest" "$bin" || fail "Couldn't create $dest and $bin"
	# Unpacked beside where it goes: moving it into place is a rename.
	work=$(mktemp -d "$dest/.tern-setup.XXXXXX") || fail "Couldn't create a folder in $dest"
	trap 'rm -rf "$work"' EXIT
	archive="$work/tern.archive"
	if [ -n "$url" ]; then
		case $fetch in
		curl) curl -fsSL --retry 3 -o "$archive" "$url" ;;
		*) wget -q -O "$archive" "$url" ;;
		esac || fail "Couldn't download Tern from $url" 3
	else
		mv "$HOME/.tern-setup.archive" "$archive" || fail "The archive sent is missing"
	fi
	case $hasher in
	sha256sum) got=$(sha256sum "$archive") ;;
	shasum) got=$(shasum -a 256 "$archive") ;;
	*) got=$sum ;;
	esac
	[ "${got%% *}" = "$sum" ] || fail "The downloaded Tern doesn't match its checksum"
	if [ "$os" = Darwin ]; then
		macos
	else
		linux
	fi
	echo "@tern=$tern"
	echo "@version=$("$tern" --version 2>/dev/null | head -n 1)"
}
main </dev/null
"#;

/// Starts the service as `$start` says (with `$tern`), lets `$key` in and
/// reports the host key.
const SERVICE: &str = concat!(
	include_str!("user_service_paths.sh"),
	r#"
set -u
fail() {
	echo "@error=$1"
	exit 1
}
authorize() {
	keys=
	if [ "$start" = systemd ] || [ "$user_systemd" = yes ]; then
		if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ]; then
			export XDG_RUNTIME_DIR="/run/user/$(id -u)"
		fi
		pid=$(systemctl --user show -p MainPID --value tern-remote.service) \
			&& keys=$(user_service_paths "$pid" keys && printf .) \
			|| fail "Couldn't read the running Tern user service's arguments; check systemctl --user status tern-remote"
		keys=${keys%.}
		case $keys in *'
'*) fail "The Tern user service's --authorized-keys path contains a newline" ;; esac
	fi
	if [ -z "$keys" ]; then
		dir="$HOME/.ssh"
		keys="$dir/authorized_keys"
		[ -d "$dir" ] || mkdir -m 700 "$dir" 2>/dev/null
	fi
	# The same key may be in already with other options or another comment:
	# match its type and blob only.
	set -f
	set -- $key
	set +f
	if ! awk -v t="$1" -v b="$2" \
		'{ for (i = 1; i < NF; i++) if ($i == t && $(i + 1) == b) found = 1 }
		END { exit !found }' "$keys" 2>/dev/null; then
		if (umask 077 && printf '%s\n' "$key" >>"$keys") 2>/dev/null; then
			echo "@authorized=1"
		else
			printf '@unauthorized=%s\n' "$keys"
		fi
	fi
}
main() {
	if [ "$start" = systemd ]; then
		# Without a logind session the user manager runs only lingering, and
		# answers only at its runtime directory.
		uid=$(id -u)
		if ! systemctl --user show-environment >/dev/null 2>&1; then
			loginctl enable-linger "$(id -un)" >/dev/null 2>&1 && linger=yes
			export XDG_RUNTIME_DIR="/run/user/$uid"
			n=0
			while [ "$n" -lt 10 ] && ! systemctl --user show-environment >/dev/null 2>&1; do
				sleep 1
				n=$((n + 1))
			done
		fi
		if ! systemctl --user show-environment >/dev/null 2>&1; then
			echo "@nosystemd=1"
			start=detached
		fi
	fi
	echo "@started=$start"
	case $start in
	systemd | launchd)
		set -- --user
		if [ "$start" = launchd ]; then
			set -- --user --start
		fi
		out=$("$tern" remote install "$@" 2>&1) \
			|| fail "tern remote install $* failed: $(printf '%s\n' "$out" | tail -n 1)"
		printf '%s\n' "$out" | sed -n 's/^WARNING: /@warning=/p'
		;;
	esac
	case $start in
	systemd)
		systemctl --user daemon-reload || fail "systemctl --user daemon-reload failed"
		systemctl --user enable --now tern-remote.service >/dev/null \
			|| fail "systemctl --user couldn't start tern-remote.service"
		if [ "$linger" != yes ]; then
			loginctl enable-linger "$(id -un)" >/dev/null 2>&1 || echo "@linger=refused"
		fi
		;;
	system)
		if [ "$(uname -s)" = Darwin ] && ! launchctl print system/so.stencil.tern.remote >/dev/null 2>&1; then
			fail "The system service is installed but not loaded: on the Mac run sudo launchctl bootstrap system /Library/LaunchDaemons/so.stencil.tern.remote.plist"
		fi
		;;
	detached)
		logs="$HOME/.local/state/tern"
		mkdir -p "$logs" || fail "Couldn't create $logs"
		if command -v setsid >/dev/null 2>&1; then
			setsid "$tern" remote serve --user >>"$logs/remote.log" 2>&1 </dev/null &
		else
			nohup "$tern" remote serve --user >>"$logs/remote.log" 2>&1 </dev/null &
		fi
		pid=$!
		sleep 1
		kill -0 "$pid" 2>/dev/null \
			|| fail "tern remote serve --user stopped: $(tail -n 1 "$logs/remote.log")"
		;;
	esac
	authorize
	# Root's own service keeps its key apart from the system service's.
	if [ "$start" != system ] && [ "$(id -u)" = 0 ]; then
		set -- --user
	else
		set --
	fi
	if out=$("$tern" remote host-key "$@" 2>/dev/null); then
		printf '@hostkey=%s\n' "$out"
	else
		printf '@hostkey-error=%s\n' "$("$tern" remote host-key "$@" 2>&1 >/dev/null | tail -n 1)"
	fi
}
main </dev/null
"#
);

/// What the command `ssh` runs on a Windows host has Windows PowerShell run
/// ([`encoded`]): reads the script's `len` bytes from standard input as
/// UTF-8 and runs it, answering on the same standard output and exiting
/// with its own status. It reads a known length rather than to the end:
/// over Win32-OpenSSH, .NET Framework's console stdin never reports the
/// end of more than 4096 bytes, so reading to it hangs (tern-sdk#373).
fn bootstrap(len: usize) -> String {
	format!(
		"$ProgressPreference = 'SilentlyContinue'; $i = [Console]::OpenStandardInput(); $b = \
		 New-Object byte[] {len}; $o = 0; while ($o -lt {len}) {{ $r = $i.Read($b, $o, {len} - $o); \
		 if ($r -le 0) {{ break }}; $o += $r }}; try {{ & ([ScriptBlock]::Create((New-Object \
		 Text.UTF8Encoding $false).GetString($b, 0, $o))) }} catch {{ \
		 [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
	)
}

/// What every Windows script starts with, before its variables: errors
/// stop it; `Say` answers a `@key=value` line in UTF-8 (a line break in
/// the value a space); `Fail` answers `@error`, printing what `$cause` (an
/// error record) says on standard error, and exits with `$code`; `Last`
/// is a text's last line that is not blank; `Run` runs a program with
/// `$arguments`, its standard input closed, for up to `$seconds`,
/// answering its exit `Code` (`$null` when it did not run or end in time),
/// `Out` and `Err`.
const WIN_PRELUDE: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8 = New-Object Text.UTF8Encoding $false
$answers = New-Object IO.StreamWriter -ArgumentList ([Console]::OpenStandardOutput()), $utf8
$answers.AutoFlush = $true
function Say($key, $value) {
	$answers.Write("@$key=$("$value" -replace '[\r\n]+', ' ')`n")
}
function Fail($message, $code = 1, $cause = $null) {
	if ($cause) {
		[Console]::Error.WriteLine($cause.Exception.Message)
	}
	Say error $message
	exit $code
}
function Last($text) {
	@("$text" -split '\r?\n' | Where-Object { $_.Trim() }) | Select-Object -Last 1
}
function Run($exe, $arguments, $seconds) {
	$ran = [pscustomobject]@{ Code = $null; Out = ''; Err = '' }
	$info = New-Object Diagnostics.ProcessStartInfo
	$info.FileName = $exe
	$info.Arguments = $arguments
	$info.UseShellExecute = $false
	$info.CreateNoWindow = $true
	$info.RedirectStandardInput = $true
	$info.RedirectStandardOutput = $true
	$info.RedirectStandardError = $true
	$info.StandardOutputEncoding = $utf8
	$info.StandardErrorEncoding = $utf8
	try {
		$process = [Diagnostics.Process]::Start($info)
	} catch {
		$ran.Err = $_.Exception.Message
		return $ran
	}
	$process.StandardInput.Close()
	$out = $process.StandardOutput.ReadToEndAsync()
	$err = $process.StandardError.ReadToEndAsync()
	if ($process.WaitForExit($seconds * 1000)) {
		$ran.Code = $process.ExitCode
	} else {
		try { $process.Kill() } catch {}
	}
	# What the program started may hold its output open: read what came.
	if ($out.Wait(2000)) {
		$ran.Out = $out.Result
	}
	if ($err.Wait(2000)) {
		$ran.Err = $err.Result
	}
	if ($null -eq $ran.Code) {
		$ran.Err = "$($ran.Err)`n$exe $arguments didn't end within $seconds s"
	}
	$ran
}
"#;

/// [`INSPECT`] for Windows: `@os=Windows`, the CPU as Windows names it
/// (lowercase: `amd64`, `arm64`), the user, a `tern` (on `PATH`, else
/// `tern.com` or `tern.exe` where the installer puts it) that counts as
/// `INSPECT`'s does, else `@stale`; `@service=user` while the user
/// service's control pipe (`\\.\pipe\tern-<user>-remote`) is there; the
/// interfaces' addresses; PowerShell's own download and hash commands.
const WIN_INSPECT: &str = r#"function Capable($tern) {
	$key = Run $tern 'remote host-key --setup-probe' 5
	if ("$($key.Out)`n$($key.Err)" -notmatch '(?m)^usage: tern remote host-key') {
		return $false
	}
	$install = Run $tern 'remote install --setup-probe' 5
	"$($install.Out)`n$($install.Err)".Contains('--user')
}
# A 32-bit PowerShell on 64-bit Windows says x86; the system's CPU is here.
$arch = $env:PROCESSOR_ARCHITEW6432
if (-not $arch) {
	$arch = $env:PROCESSOR_ARCHITECTURE
}
Say os Windows
Say arch ("$arch".ToLowerInvariant())
Say user $env:USERNAME
$candidates = @()
$command = Get-Command tern -CommandType Application -ErrorAction SilentlyContinue |
	Select-Object -First 1
if ($command) {
	$candidates += $command.Path
}
if ($env:LOCALAPPDATA) {
	$programs = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'Tern'
	$candidates += (Join-Path $programs 'tern.com'), (Join-Path $programs 'tern.exe')
}
# tern.com and tern.exe in one folder are one build: the first found speaks.
$seen = @()
$stale = $null
foreach ($tern in $candidates) {
	$folder = Split-Path -Parent $tern
	if ($seen -contains $folder -or -not (Test-Path -LiteralPath $tern -PathType Leaf)) {
		continue
	}
	$seen += $folder
	$version = @((Run $tern '--version' 5).Out -split '\r?\n')[0].Trim()
	if ($version -like 'tern *' -and (Capable $tern)) {
		Say tern $tern
		Say version $version
		$stale = $null
		break
	}
	if (-not $stale) {
		$stale = $tern
	}
}
if ($stale) {
	Say stale $stale
}
$service = 'none'
try {
	$pipe = "tern-$($env:USERNAME)-remote"
	$pipes = [IO.Directory]::GetFiles('\\.\pipe\')
	if ($pipes | Where-Object { [IO.Path]::GetFileName($_) -eq $pipe }) {
		$service = 'user'
	}
} catch {}
Say service $service
try {
	foreach ($interface in [Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
		if ($interface.OperationalStatus -ne 'Up' -or $interface.NetworkInterfaceType -eq 'Loopback') {
			continue
		}
		foreach ($unicast in $interface.GetIPProperties().UnicastAddresses) {
			Say addr ($unicast.Address.ToString())
		}
	}
} catch {}
Say fetch Invoke-WebRequest
Say hasher Get-FileHash
"#;

/// Takes the archive's `len` bytes this machine sends on standard input
/// into `%USERPROFILE%\.tern-setup.zip`, where [`WIN_INSTALL`] looks for
/// it; a known length, not to the end, as in [`bootstrap`].
fn win_receive(len: u64) -> String {
	format!(
		r"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$i = [Console]::OpenStandardInput()
$file = $null
try {{
	$file = [IO.File]::Create((Join-Path $HOME '.tern-setup.zip'))
	$b = New-Object byte[] 65536
	$left = [long]{len}
	while ($left -gt 0) {{
		$r = $i.Read($b, 0, [int][Math]::Min([long]$b.Length, $left))
		if ($r -le 0) {{ break }}
		$file.Write($b, 0, $r)
		$left -= $r
	}}
}} catch {{
	[Console]::Error.WriteLine($_.Exception.Message)
	exit 1
}} finally {{
	if ($file) {{ $file.Dispose() }}
}}
"
	)
}

/// [`INSTALL`] for Windows: downloads `$url` (or takes the archive this
/// machine sent), checks its SHA-256 `$sum`, unpacks it and moves the
/// entries of its `tern` folder into `%LOCALAPPDATA%\Programs\Tern`, each
/// one there first set aside as `.<name>.old-<stamp>` (a running program
/// can be renamed, not replaced; the updater deletes what is set aside)
/// and everything put back should a move fail. Answers `tern.com` (which
/// runs commands and waits for them) as `@tern`.
const WIN_INSTALL: &str = r#"$dir = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'Tern'
$stamp = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
$work = Join-Path $dir ".setup-$stamp"
try {
	[void][IO.Directory]::CreateDirectory($work)
} catch {
	Fail "Couldn't create a folder in $dir" 1 $_
}
try {
	$archive = Join-Path $work 'tern.zip'
	if ($url) {
		try {
			# Older Windows PowerShell offers only TLS 1.0 and 1.1 by default.
			[Net.ServicePointManager]::SecurityProtocol =
				[Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
			Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
		} catch {
			Fail "Couldn't download Tern" 3 $_
		}
	} else {
		try {
			Move-Item -LiteralPath (Join-Path $HOME '.tern-setup.zip') -Destination $archive
		} catch {
			Fail 'The archive sent is missing' 1 $_
		}
	}
	if ((Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash -ne $sum) {
		Fail "The downloaded Tern doesn't match its checksum"
	}
	try {
		Add-Type -AssemblyName System.IO.Compression.FileSystem
		[IO.Compression.ZipFile]::ExtractToDirectory($archive, $work)
	} catch {
		Fail "Couldn't unpack Tern" 1 $_
	}
	$new = Join-Path $work 'tern'
	if (-not (Test-Path -LiteralPath (Join-Path $new 'tern.exe') -PathType Leaf)) {
		Fail 'The archive has no tern\tern.exe'
	}
	$moves = @()
	try {
		foreach ($entry in @(Get-ChildItem -LiteralPath $new -Force)) {
			$move = [pscustomobject]@{ To = (Join-Path $dir $entry.Name); Aside = $null; Placed = $false }
			$moves += $move
			if (Test-Path -LiteralPath $move.To) {
				$aside = Join-Path $dir ".$($entry.Name).old-$stamp"
				Move-Item -LiteralPath $move.To -Destination $aside
				$move.Aside = $aside
			}
			Move-Item -LiteralPath $entry.FullName -Destination $move.To
			$move.Placed = $true
		}
	} catch {
		$cause = $_
		foreach ($move in $moves) {
			if ($move.Placed) {
				Remove-Item -LiteralPath $move.To -Recurse -Force -ErrorAction SilentlyContinue
			}
			if ($move.Aside) {
				Move-Item -LiteralPath $move.Aside -Destination $move.To -ErrorAction SilentlyContinue
			}
		}
		Fail "Couldn't move Tern into $dir" 1 $cause
	}
	# What runs (the session daemon, a window) stays set aside.
	foreach ($move in $moves) {
		if ($move.Aside) {
			Remove-Item -LiteralPath $move.Aside -Recurse -Force -ErrorAction SilentlyContinue
		}
	}
	$tern = Join-Path $dir 'tern.com'
	if (-not (Test-Path -LiteralPath $tern -PathType Leaf)) {
		$tern = Join-Path $dir 'tern.exe'
	}
	Say tern $tern
	Say version (@((Run $tern '--version' 30).Out -split '\r?\n')[0].Trim())
} finally {
	Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
"#;

/// [`SERVICE`] for Windows: lets `$key` into
/// `%USERPROFILE%\.ssh\authorized_keys` (the user service's), starts the
/// user service with `$tern remote install --user` unless `$start` says it
/// runs, and reports its host key. Its last answer is `@end` and its exit
/// status: the service may hold the session's pipes, so they need not close
/// when the script ends.
const WIN_SERVICE: &str = r#"$dir = Join-Path $env:USERPROFILE '.ssh'
$keys = Join-Path $dir 'authorized_keys'
# The same key may be in already with other options or another comment:
# match its type and blob only.
$words = $key.Trim() -split '\s+'
$found = $false
try {
	if (Test-Path -LiteralPath $keys -PathType Leaf) {
		foreach ($line in [IO.File]::ReadAllLines($keys)) {
			$have = $line.Trim() -split '\s+'
			for ($i = 0; $i -lt $have.Count - 1; $i++) {
				if ($have[$i] -ceq $words[0] -and $have[$i + 1] -ceq $words[1]) {
					$found = $true
				}
			}
		}
	}
} catch {}
if (-not $found) {
	try {
		[void][IO.Directory]::CreateDirectory($dir)
		$text = "$key`n"
		if (Test-Path -LiteralPath $keys -PathType Leaf) {
			$bytes = [IO.File]::ReadAllBytes($keys)
			if ($bytes.Length -gt 0 -and $bytes[-1] -ne 10) {
				$text = "`n$text"
			}
		}
		[IO.File]::AppendAllText($keys, $text, $utf8)
		Say authorized 1
	} catch {
		Say unauthorized $keys
	}
}
Say started $start
if ($start -ne 'running') {
	$ran = Run $tern 'remote install --user' 120
	if ($ran.Code -ne 0) {
		Say error "tern remote install --user failed: $(Last "$($ran.Out)`n$($ran.Err)")"
		Say end 1
		exit 1
	}
	foreach ($line in ("$($ran.Out)`n$($ran.Err)" -split '\r?\n')) {
		if ($line.StartsWith('WARNING: ')) {
			Say warning ($line.Substring(9))
		}
	}
}
$ran = Run $tern 'remote host-key --user' 30
if ($ran.Code -eq 0) {
	Say hostkey ($ran.Out.Trim())
} else {
	Say hostkey-error (Last $ran.Err)
}
Say end 0
"#;

/// What a setup needs besides the destination.
#[derive(Clone, Debug)]
pub struct SetupOptions {
	/// Whether `ssh` may ask (a password, a passphrase, a new host key) on
	/// this process's terminal; otherwise it runs with `BatchMode=yes`.
	pub interactive: bool,
	/// The `known_hosts` the host's key is pinned in
	/// ([`known_hosts_path`](super::known_hosts_path)).
	pub known_hosts: PathBuf,
}

/// A step of a setup, in order; scenarios spell it by its word
/// (`remote setup-step install`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum SetupStep {
	/// Logging in over SSH.
	#[op("login")]
	Login,
	/// Finding out what the host is and has.
	#[op("inspect")]
	Inspect,
	/// Installing Tern there (or finding it there).
	#[op("install")]
	Install,
	/// Letting this device in and starting the service.
	#[op("service")]
	Service,
	/// Pinning the host's key and choosing how to reach it.
	#[op("route")]
	Route,
}

impl SetupStep {
	/// The step as a person reads it while it runs ("Logging in").
	pub fn describe(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Login => stencil_i18n::tr!("daemon.remote_setup.logging_ssh"),
			Self::Inspect => stencil_i18n::tr!("daemon.remote_setup.looking_around"),
			Self::Install => stencil_i18n::tr!("daemon.remote_setup.installing"),
			Self::Service => stencil_i18n::tr!("daemon.remote_setup.starting_s_service"),
			Self::Route => stencil_i18n::tr!("daemon.remote_setup.finding_way_there"),
		}
	}
}

/// What a setup reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEvent {
	/// A step started.
	Step(SetupStep),
	/// One line on how the current step goes ("Downloading Tern 0.5.1 on
	/// spark…").
	Note(String),
	/// Done: the host is ready to add.
	Done(SetupDone),
	/// Stopped at `step`.
	Failed {
		/// The step that failed.
		step:           SetupStep,
		/// Why, as one sentence.
		error:          String,
		/// `ssh` wanted to ask something (a password, a passphrase, a new
		/// host key) that `BatchMode` refused: running the setup in a
		/// terminal would let it.
		needs_terminal: bool,
	},
}

/// A host set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupDone {
	/// How Tern reaches it: `user@host` over UDP, else `user@<endpoint id>`
	/// through the relay. Its key is pinned already, unless only root may
	/// read it (a system service's): then the first connection asks.
	pub spec: HostSpec,
	/// The destination as the user named it, to name the host by.
	pub name: String,
}

/// A setup under way on its own thread, reporting [`SetupEvent`]s and
/// waking whoever polls. Dropping it cancels.
#[derive(Debug)]
pub struct Setup {
	/// What the thread and [`Setup::cancel`] share.
	shared: Arc<Shared>,
	/// What the thread reports.
	events: Receiver<SetupEvent>,
}

impl Setup {
	/// Sets up `destination`: what `ssh` takes (an `~/.ssh/config` alias or
	/// `[user@]host`), optionally with `:port` for SSH's port. `wake` is
	/// called at every event.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(
		destination: &str,
		options: SetupOptions,
		wake: stencil_thread::Wake,
	) -> io::Result<Self> {
		let shared = Arc::new(Shared::default());
		let (tx, events) = flume::unbounded();
		let (destination, worker) = (destination.trim().to_owned(), Arc::clone(&shared));
		stencil_thread::Builder::new("tern-remote-setup", stencil_thread::Qos::User).spawn(
			move || {
				let mut emit = |event| {
					let _ = tx.send(event);
					wake.wake();
				};
				work(&destination, &options, &worker, &mut emit);
			},
		)?;
		Ok(Self { shared, events })
	}

	/// The events reported since the last poll, in order.
	pub fn poll(&self) -> Vec<SetupEvent> {
		let mut events = Vec::new();
		while let Ok(event) = self.events.try_recv() {
			events.push(event);
		}
		events
	}

	/// Stops the setup: kills its `ssh`; nothing but a
	/// [`SetupEvent::Failed`] already under way follows.
	pub fn cancel(&self) {
		self.shared.stop();
	}
}

impl Drop for Setup {
	fn drop(&mut self) {
		self.cancel();
	}
}

/// What the setup thread and [`Setup::cancel`] share.
#[derive(Debug, Default)]
struct Shared {
	/// Set to stop.
	cancel:  AtomicBool,
	/// The `ssh` running a command now.
	command: Mutex<Option<Child>>,
	/// The `ssh` control master the commands ride (Unix).
	master:  Mutex<Option<Child>>,
}

impl Shared {
	/// Whether the setup was canceled.
	fn canceled(&self) -> bool {
		self.cancel.load(Ordering::Relaxed)
	}

	/// [`Halt::Canceled`] once canceled.
	fn check(&self) -> Result<(), Halt> {
		if self.canceled() {
			Err(Halt::Canceled)
		} else {
			Ok(())
		}
	}

	/// Cancels and kills every `ssh` (the thread reaps them).
	fn stop(&self) {
		self.cancel.store(true, Ordering::Relaxed);
		for slot in [&self.command, &self.master] {
			if let Some(child) = slot.lock().as_mut() {
				let _ = child.kill();
			}
		}
	}

	/// Gives the command's `ssh`, whose remote command said it ended, up to
	/// `wait` to exit, then kills it.
	fn finish(&self, wait: Duration) {
		let deadline = Instant::now() + wait;
		loop {
			// The lock goes before the sleep: canceling takes it on the UI
			// thread.
			let runs = self
				.command
				.lock()
				.as_mut()
				.is_some_and(|child| matches!(child.try_wait(), Ok(None)));
			if !runs {
				return;
			}
			if Instant::now() >= deadline {
				break;
			}
			thread::sleep(TICK);
		}
		tracing::info!("ssh stays after its command ended; ending it");
		if let Some(child) = self.command.lock().as_mut() {
			let _ = child.kill();
		}
	}

	/// Ends the control master, if one runs.
	fn end_master(&self) {
		let master = self.master.lock().take();
		if let Some(mut master) = master {
			let _ = master.kill();
			let _ = master.wait();
		}
	}
}

/// Why a setup stopped short of done.
enum Halt {
	/// [`Setup::cancel`].
	Canceled,
	/// A step failed (see [`SetupEvent::Failed`]).
	Failed {
		/// The step.
		step:           SetupStep,
		/// Why.
		error:          String,
		/// Whether a terminal would have helped.
		needs_terminal: bool,
	},
}

impl Halt {
	/// `step` failed for `error`, which a terminal would not help.
	fn failed(step: SetupStep, error: impl Into<String>) -> Self {
		Self::Failed { step, error: error.into(), needs_terminal: false }
	}
}

/// The setup thread: runs the setup and reports how it ended.
fn work(
	destination: &str,
	options: &SetupOptions,
	shared: &Shared,
	emit: &mut dyn FnMut(SetupEvent),
) {
	let _span = tracing::info_span!("remote_setup").entered();
	let started = Instant::now();
	let outcome = setup(destination, options, shared, emit);
	shared.end_master();
	match outcome {
		Ok(done) => {
			tracing::info!(
				elapsed_ms = started.elapsed().as_millis(),
				relay = done.spec.endpoint_id().is_some(),
				"remote setup done"
			);
			emit(SetupEvent::Done(done));
		},
		Err(Halt::Canceled) => tracing::info!("remote setup canceled"),
		Err(Halt::Failed { step, error, needs_terminal }) => {
			tracing::warn!(?step, needs_terminal, "remote setup failed");
			emit(SetupEvent::Failed { step, error, needs_terminal });
		},
	}
}

/// Reports that `step` starts.
fn enter(step: SetupStep, emit: &mut dyn FnMut(SetupEvent)) {
	tracing::info!(?step, "remote setup step");
	emit(SetupEvent::Step(step));
}

/// The setup, step by step.
fn setup(
	typed: &str,
	options: &SetupOptions,
	shared: &Shared,
	emit: &mut dyn FnMut(SetupEvent),
) -> Result<SetupDone, Halt> {
	enter(SetupStep::Login, emit);
	let destination = Destination::parse(typed).map_err(|e| Halt::failed(SetupStep::Login, e))?;
	let ssh = Ssh::new(destination, options.interactive, shared).map_err(|e| {
		Halt::failed(
			SetupStep::Login,
			stencil_i18n::tr!(
				"daemon.remote_setup.make_temporary_folder",
				e = stencil_i18n::Arg::display(&e),
			),
		)
	})?;
	let effective = ssh.effective();
	ssh.login()?;

	enter(SetupStep::Inspect, emit);
	let report = ssh.inspect(emit)?;

	enter(SetupStep::Install, emit);
	let tern = ssh.install(&report, emit)?;

	enter(SetupStep::Service, emit);
	let key = ssh.serve(&report, &tern, emit)?;

	enter(SetupStep::Route, emit);
	let user = Some(report.user.clone())
		.filter(|u| !u.is_empty())
		.or_else(|| effective.user.clone());
	let interfaces = Interfaces::current();
	let on_network = |ip: IpAddr| {
		interfaces
			.toward(SocketAddr::new(ip, DEFAULT_PORT))
			.is_some()
	};
	let candidates = candidates(&effective, &ssh.destination.host, &report.addrs, on_network)
		.into_iter()
		.map(|host| HostSpec { host, port: DEFAULT_PORT, user: user.clone() })
		.collect();
	let known = KnownHosts::at(&options.known_hosts);
	let spec = ssh.route(candidates, user.as_deref(), key, &known, emit)?;
	Ok(SetupDone { spec, name: typed.trim().to_owned() })
}

/// The most host addresses probed for UDP besides `ssh`'s host name.
const MAX_ADDRESSES: usize = 6;

/// Where UDP may reach the host, best first: the host name `ssh` connects
/// to (as typed when `ssh -G` said nothing) unless a proxy carries `ssh`
/// there (the name is then the proxy's business, often a local port), then
/// the host's own addresses ([`ranked`], `on_network` saying which this
/// machine reaches over a private network).
fn candidates(
	effective: &Effective,
	typed: &str,
	addrs: &[IpAddr],
	on_network: impl Fn(IpAddr) -> bool,
) -> Vec<String> {
	let mut out = Vec::new();
	if !effective.proxied {
		out.push(
			effective
				.hostname
				.clone()
				.unwrap_or_else(|| typed.to_owned()),
		);
	}
	for addr in ranked(addrs, on_network).into_iter().take(MAX_ADDRESSES) {
		let addr = addr.to_string();
		if !out.contains(&addr) {
			out.push(addr);
		}
	}
	out
}

/// `addrs` worth probing, best first: those `on_network` says this machine
/// reaches over a private network (Tailscale, Cloudflare Mesh), then
/// private ones (RFC 1918, unique local), then the rest; IPv4 before IPv6
/// in each, else in the order given. Loopback, link-local, unspecified and
/// multicast addresses reach nothing from here.
fn ranked(addrs: &[IpAddr], on_network: impl Fn(IpAddr) -> bool) -> Vec<IpAddr> {
	let rank = |addr: &IpAddr| match addr {
		_ if on_network(*addr) => u8::from(addr.is_ipv6()),
		IpAddr::V4(v4) if v4.is_private() => 2,
		IpAddr::V6(v6) if v6.segments()[0] & 0xfe00 == 0xfc00 => 3,
		IpAddr::V4(_) => 4,
		IpAddr::V6(_) => 5,
	};
	let useless = |addr: &IpAddr| {
		addr.is_loopback()
			|| addr.is_unspecified()
			|| addr.is_multicast()
			|| match addr {
				IpAddr::V4(v4) => v4.is_link_local(),
				IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
			}
	};
	let mut out: Vec<IpAddr> = Vec::new();
	for addr in addrs.iter().filter(|a| !useless(a)) {
		if !out.contains(addr) {
			out.push(*addr);
		}
	}
	out.sort_by_key(rank);
	out
}

/// Where the user asked to set up, as `ssh` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Destination {
	/// `[user@]host`, `ssh`'s destination.
	target: String,
	/// The host as named (an alias, a name, an address), for messages.
	host:   String,
	/// SSH's port, when named.
	port:   Option<u16>,
}

impl Destination {
	/// `[ssh://][user@]host[:port]` (`[v6]:port` for an IPv6 address with a
	/// port).
	fn parse(text: &str) -> Result<Self, String> {
		let text = text.trim();
		let text = text.strip_prefix("ssh://").unwrap_or(text);
		let text = text.strip_suffix('/').unwrap_or(text);
		let bad = || format!("{text:?} isn't a host ssh can log in to");
		if text.is_empty() {
			return Err(stencil_i18n::tr!("daemon.remote_setup.name_host_set_up").into_owned());
		}
		if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
			return Err(bad());
		}
		let (user, rest) = match text.rsplit_once('@') {
			Some(("", _)) => return Err(bad()),
			Some((user, rest)) => (Some(user), rest),
			None => (None, text),
		};
		let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
			let (host, after) = inner.split_once(']').ok_or_else(bad)?;
			match after {
				"" => (host, None),
				after => (host, Some(after.strip_prefix(':').ok_or_else(bad)?)),
			}
		} else {
			match rest.split_once(':') {
				// A bare IPv6 address has several colons and no port.
				Some((host, port)) if !port.contains(':') => (host, Some(port)),
				_ => (rest, None),
			}
		};
		// A leading dash would be an option to `ssh`.
		if host.is_empty() || host.starts_with('-') || user.is_some_and(|u| u.starts_with('-')) {
			return Err(bad());
		}
		let port = port
			.map(|p| {
				p.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| {
					stencil_i18n::tr!("daemon.remote_setup.isn_port", p = format!("{:?}", p),)
				})
			})
			.transpose()?;
		let target = match user {
			Some(user) => format!("{user}@{host}"),
			None => host.to_owned(),
		};
		Ok(Self { target, host: host.to_owned(), port })
	}
}

/// What `ssh -G` says it would use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Effective {
	/// The host name or address it connects to (`HostName`).
	hostname: Option<String>,
	/// The user it logs in as.
	user:     Option<String>,
	/// Whether a `ProxyCommand` or `ProxyJump` carries the connection, so
	/// the host name need not be the host's address.
	proxied:  bool,
}

impl Effective {
	/// `ssh -G`'s output: a lowercase keyword and its value per line.
	fn parse(text: &str) -> Self {
		let mut out = Self::default();
		for line in text.lines() {
			let Some((keyword, value)) = line.trim().split_once(' ') else {
				continue;
			};
			let value = Some(value.trim().to_owned()).filter(|v| !v.is_empty());
			match keyword {
				"hostname" => out.hostname = value,
				"user" => out.user = value,
				"proxycommand" | "proxyjump" => {
					out.proxied |= value.is_some_and(|v| !v.eq_ignore_ascii_case("none"));
				},
				_ => {},
			}
		}
		out
	}
}

/// A Tern service already running on the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Running {
	/// None.
	#[default]
	None,
	/// The system's (systemd unit or launchd daemon).
	System,
	/// The user's own (systemd user unit, launch agent, Windows' user
	/// service).
	User,
	/// An older macOS agent that stops when the desktop session ends.
	Gui,
	/// A `tern remote serve` of the user's outside any service manager.
	Process,
}

/// A `tern` on the host that has what setting up takes (`--version`,
/// `tern remote host-key`, `tern remote install --user`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tern {
	/// Where.
	path:    String,
	/// What `tern --version` said (`0.5.1 (abc1234)`).
	version: String,
}

/// What [`INSPECT`] (or [`WIN_INSPECT`]) found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Report {
	/// `uname -s`; `Windows` on Windows.
	os:      String,
	/// `uname -m`; on Windows the CPU as it names it, lowercase (`amd64`,
	/// `arm64`).
	arch:    String,
	/// Whether the C library is musl (Linux).
	musl:    bool,
	/// The user logged in as.
	user:    String,
	/// A `tern` there that will do.
	tern:    Option<Tern>,
	/// Where a `tern` too old (or broken) to use is, when no good one is:
	/// left alone, a current one goes into `~/.local` (on macOS into
	/// `~/Applications/Tern.app`, on Windows into
	/// `%LOCALAPPDATA%\Programs\Tern`, either replacing one there).
	stale:   Option<String>,
	/// A Tern service running there.
	service: Running,
	/// Whether the user's systemd manager answers.
	systemd: bool,
	/// Whether systemd and logind run, so lingering would start the user's
	/// manager when it does not answer (no logind session over `ssh`).
	logind:  bool,
	/// Whether the user's systemd manager lingers (runs without a login).
	linger:  bool,
	/// `curl` or `wget`, whichever is there first (`Invoke-WebRequest` on
	/// Windows).
	fetch:   Option<String>,
	/// `sha256sum` or `shasum`, whichever is there first (`Get-FileHash` on
	/// Windows).
	hasher:  Option<String>,
	/// The host's own addresses, as its interfaces list them.
	addrs:   Vec<IpAddr>,
}

impl Report {
	/// The report in a script's `@key=value` answers.
	fn parse(pairs: &[(String, String)]) -> Self {
		let mut out = Self::default();
		let mut tern = None;
		let mut version = None;
		for (key, value) in pairs {
			let some = || Some(value.clone()).filter(|v| !v.is_empty());
			match key.as_str() {
				"os" => out.os.clone_from(value),
				"arch" => out.arch.clone_from(value),
				"libc" => out.musl = value == "musl",
				"user" => out.user.clone_from(value),
				"tern" => tern = some(),
				"stale" => out.stale = some(),
				"version" => version = value.strip_prefix("tern ").map(|v| v.trim().to_owned()),
				"service" => {
					out.service = match value.as_str() {
						"system" => Running::System,
						"user" => Running::User,
						"gui" => Running::Gui,
						"process" => Running::Process,
						_ => Running::None,
					};
				},
				"systemd" => out.systemd = value == "1",
				"logind" => out.logind = value == "1",
				"addr" => {
					// macOS names an IPv6 address's interface after a `%`.
					let addr = value.split('%').next().unwrap_or_default();
					out.addrs.extend(addr.parse::<IpAddr>());
				},
				"linger" => out.linger = value == "yes",
				"fetch" => out.fetch = some(),
				"hasher" => out.hasher = some(),
				_ => {},
			}
		}
		out.tern = tern
			.zip(version)
			.map(|(path, version)| Tern { path, version });
		out
	}

	/// The build service's target for the host ([`service::target`]'s names).
	///
	/// # Errors
	/// Tern has no build for the system or CPU.
	fn target(&self) -> Result<&'static str, String> {
		let arm = matches!(self.arch.as_str(), "aarch64" | "arm64");
		let intel = matches!(self.arch.as_str(), "x86_64" | "amd64");
		Ok(match (self.os.as_str(), arm, intel, self.musl) {
			("Linux", true, _, false) => "linux-arm64",
			("Linux", true, _, true) => "linux-musl-arm64",
			("Linux", _, true, false) => "linux-x86_64",
			("Linux", _, true, true) => "linux-musl-x86_64",
			("Darwin", true, ..) => "macos-arm64",
			("Darwin", _, true, _) => "macos-x86_64",
			("Windows", true, ..) => "windows-arm64",
			("Windows", _, true, _) => "windows-x86_64",
			_ => {
				return Err(stencil_i18n::tr!(
					"daemon.remote_setup.has_no_build",
					os = stencil_i18n::Arg::display(&self.os),
					arch = stencil_i18n::Arg::display(&self.arch),
				));
			},
		})
	}

	/// The `tern` there, when it runs.
	fn working(&self) -> Option<(&str, &str)> {
		let tern = self.tern.as_ref()?;
		Some((tern.path.as_str(), tern.version.as_str()))
	}

	/// Whether the host runs Windows (the Windows scripts answered).
	fn windows(&self) -> bool {
		self.os == "Windows"
	}
}

/// How the service step starts Tern's service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
	/// It runs already.
	Running,
	/// The system's runs: nothing to start.
	System,
	/// A systemd user unit.
	Systemd,
	/// A launch agent.
	Launchd,
	/// `tern remote serve --user`, detached.
	Detached,
	/// Windows' user service, which `tern remote install --user` starts
	/// and has start at every sign-in.
	Windows,
}

impl Start {
	/// How the host is set to serve: the service running there, else the
	/// host's own service manager.
	fn plan(report: &Report) -> Self {
		match report.service {
			Running::System => Self::System,
			Running::User | Running::Process => Self::Running,
			Running::None if report.windows() => Self::Windows,
			Running::Gui => Self::Launchd,
			Running::None if report.os == "Darwin" => Self::Launchd,
			Running::None if report.systemd || report.logind => Self::Systemd,
			Running::None => Self::Detached,
		}
	}

	/// The script's `$start`.
	const fn name(self) -> &'static str {
		match self {
			Self::Running => "running",
			Self::System => "system",
			Self::Systemd => "systemd",
			Self::Launchd => "launchd",
			Self::Detached => "detached",
			Self::Windows => "windows",
		}
	}

	/// The start the script's `@started` names.
	fn named(name: &str) -> Option<Self> {
		[Self::Running, Self::System, Self::Systemd, Self::Launchd, Self::Detached, Self::Windows]
			.into_iter()
			.find(|start| start.name() == name)
	}
}

/// `tern remote host-key`'s answer.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct HostKey {
	/// The endpoint id.
	endpoint_id: String,
	/// The `SHA256:` fingerprint.
	fingerprint: String,
}

/// When a remote command is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
	/// Once its output closes.
	Closed,
	/// Once it answers `@end` with its exit status, or its output closes:
	/// what it started may hold the session, and so its output, open.
	Said,
}

/// What a command prints on standard error, read on a thread of its own.
struct Drain {
	/// What came so far.
	bytes:  Arc<Mutex<Vec<u8>>>,
	/// Disconnected once standard error closed.
	closed: Receiver<()>,
}

impl Drain {
	/// Reads `source` until it closes.
	fn start(mut source: impl Read + Send + 'static) -> Self {
		let bytes = Arc::new(Mutex::new(Vec::new()));
		let (open, closed) = flume::bounded(0);
		let sink = Arc::clone(&bytes);
		let reader = stencil_thread::Builder::new("tern-setup-stderr", stencil_thread::Qos::User)
			.spawn(move || {
				let _open: flume::Sender<()> = open;
				let mut chunk = [0; 4096];
				loop {
					match source.read(&mut chunk) {
						Ok(0) => break,
						Ok(len) => sink.lock().extend_from_slice(&chunk[..len]),
						Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
						Err(_) => break,
					}
				}
			});
		if let Err(error) = reader {
			tracing::warn!(%error, "cannot start the setup stderr reader");
		}
		Self { bytes, closed }
	}

	/// All of it once it closed; with `wait`, what came by then.
	fn text(self, wait: Option<Duration>) -> String {
		let _ = match wait {
			Some(wait) => self.closed.recv_timeout(wait).is_ok(),
			None => self.closed.recv().is_ok(),
		};
		String::from_utf8_lossy(&self.bytes.lock()).into_owned()
	}
}

/// A remote command's outcome.
struct Ran {
	/// How it exited (`ssh`'s own failures exit 255).
	status: ExitStatus,
	/// Its `@key=value` answers, in order.
	pairs:  Vec<(String, String)>,
	/// What it (and `ssh`) printed on standard error.
	stderr: String,
}

impl Ran {
	/// The last answer for `key`.
	fn get(&self, key: &str) -> Option<&str> {
		self
			.pairs
			.iter()
			.rev()
			.find(|(k, _)| k == key)
			.map(|(_, v)| v.as_str())
	}
}

/// A private temporary folder, removed when dropped: the control socket,
/// the master's log, a downloaded archive, the probe's empty
/// `known_hosts`.
#[derive(Debug)]
struct Scratch(PathBuf);

impl Scratch {
	/// A new folder only this user can enter.
	fn new() -> io::Result<Self> {
		let base = env::temp_dir();
		let stamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or_default(|d| d.subsec_nanos());
		for attempt in 0..16u32 {
			let path =
				base.join(format!("tern-setup-{}-{}", std::process::id(), stamp.wrapping_add(attempt)));
			match stencil_os::fs::private_dirs().create(&path) {
				Ok(()) => return Ok(Self(path)),
				Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
				Err(error) => return Err(error),
			}
		}
		Err(io::Error::new(
			io::ErrorKind::AlreadyExists,
			stencil_i18n::tr!("daemon.remote_setup.no_free_temporary_folder_name",).into_owned(),
		))
	}
}

impl Drop for Scratch {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

/// `ssh` to the destination, the commands riding one control master on
/// Unix. Dropping it ends the master.
struct Ssh<'a> {
	/// Where.
	destination: Destination,
	/// Whether `ssh` may ask on the terminal.
	interactive: bool,
	/// The cancel flag and the children.
	shared:      &'a Shared,
	/// The control socket (Unix).
	control:     Option<PathBuf>,
	/// The private folder.
	scratch:     Scratch,
}

impl Drop for Ssh<'_> {
	fn drop(&mut self) {
		self.shared.end_master();
	}
}

impl<'a> Ssh<'a> {
	/// `ssh` to `destination`.
	///
	/// # Errors
	/// The private folder could not be made.
	fn new(destination: Destination, interactive: bool, shared: &'a Shared) -> io::Result<Self> {
		let scratch = Scratch::new()?;
		let control = cfg!(unix).then(|| scratch.0.join("c"));
		Ok(Self { destination, interactive, shared, control, scratch })
	}

	/// The host as the user named it.
	fn host(&self) -> &str {
		&self.destination.host
	}

	/// `ssh` with nothing but how to reach the host: the port, and on
	/// Windows without a console window unless it may ask.
	fn bare(&self) -> Command {
		let mut command = Command::new("ssh");
		if !self.interactive {
			stencil_os::console::windowless(&mut command);
		}
		if let Some(port) = self.destination.port {
			command.arg("-p").arg(port.to_string());
		}
		command
	}

	/// `ssh` with the setup's options and the control socket.
	fn ssh(&self) -> Command {
		let mut command = self.bare();
		command.args(["-o", CONNECT_TIMEOUT, "-o", "LogLevel=ERROR"]);
		if !self.interactive {
			command.args(["-o", "BatchMode=yes"]);
		}
		if let Some(control) = &self.control {
			command.arg("-S").arg(control);
		}
		command
	}

	/// What `ssh -G` says it would connect to; nothing when it cannot say.
	fn effective(&self) -> Effective {
		let mut command = self.bare();
		command
			.arg("-G")
			.arg("--")
			.arg(&self.destination.target)
			.stdin(Stdio::null())
			.stderr(Stdio::null());
		match command.output() {
			Ok(out) if out.status.success() => Effective::parse(&String::from_utf8_lossy(&out.stdout)),
			Ok(out) => {
				tracing::debug!(status = %out.status, "ssh -G failed");
				Effective::default()
			},
			Err(error) => {
				tracing::debug!(%error, "ssh -G did not run");
				Effective::default()
			},
		}
	}

	/// Logs in: on Unix starts the control master and waits for its socket,
	/// elsewhere runs [`LOGIN_PROBE`].
	fn login(&self) -> Result<(), Halt> {
		let _span = tracing::debug_span!("remote_setup_login").entered();
		let step = SetupStep::Login;
		let Some(control) = &self.control else {
			let ran = self.run(step, LOGIN_PROBE, None, &mut |_, _| {})?;
			return ran
				.status
				.success()
				.ok_or_else(|| self.ssh_failure(step, &ran.stderr));
		};
		let log = self.scratch.0.join("master.log");
		let file =
			File::create(&log).map_err(|e| Halt::failed(step, format!("{}: {e}", log.display())))?;
		let master = self
			.ssh()
			.args(["-M", "-N", "-o", "ControlPersist=no", "--"])
			.arg(&self.destination.target)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(file)
			.spawn()
			.map_err(|e| spawn_failure(step, &e))?;
		*self.shared.master.lock() = Some(master);
		let started = Instant::now();
		loop {
			self.shared.check()?;
			if control.exists() {
				return Ok(());
			}
			let exited = match self.shared.master.lock().as_mut() {
				Some(master) => master.try_wait().map(|status| status.is_some()),
				None => Ok(true),
			};
			match exited {
				Ok(false) => {},
				Ok(true) => {
					self.shared.check()?;
					let text = fs::read_to_string(&log).unwrap_or_default();
					return Err(self.ssh_failure(step, &text));
				},
				Err(error) => {
					return Err(Halt::failed(
						step,
						stencil_i18n::tr!(
							"daemon.remote_setup.ssh",
							error = stencil_i18n::Arg::display(&error),
						),
					));
				},
			}
			if !self.interactive && started.elapsed() > LOGIN_LIMIT {
				return Err(Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.ssh_didn_log_within_s",
						host = stencil_i18n::Arg::display(&self.host()),
						as_secs = stencil_i18n::Arg::display(&LOGIN_LIMIT.as_secs()),
					),
				));
			}
			thread::sleep(TICK);
		}
	}

	/// Runs `remote` there (through the master when there is one), feeding
	/// it `input`; `on_pair` hears each `@key=value` line as it comes.
	/// Canceling kills it.
	fn run(
		&self,
		step: SetupStep,
		remote: &str,
		input: Option<&mut (dyn Read + Send)>,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		self.follow(step, self.command(remote), input, on_pair, Ending::Closed)
	}

	/// `ssh` running `remote` there, through the master when there is one.
	fn command(&self, remote: &str) -> Command {
		let mut command = self.ssh();
		if self.control.is_some() {
			command.args(["-o", "ControlMaster=no"]);
		}
		command
			.args(["-T", "--"])
			.arg(&self.destination.target)
			.arg(remote);
		command
	}

	/// Runs `command`, an `ssh`, as [`Self::run`] does, until `ending`.
	fn follow(
		&self,
		step: SetupStep,
		mut command: Command,
		input: Option<&mut (dyn Read + Send)>,
		on_pair: &mut dyn FnMut(&str, &str),
		ending: Ending,
	) -> Result<Ran, Halt> {
		self.shared.check()?;
		let mut child = command
			.stdin(if input.is_some() {
				Stdio::piped()
			} else {
				Stdio::null()
			})
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.map_err(|e| spawn_failure(step, &e))?;
		let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
		*self.shared.command.lock() = Some(child);
		if self.shared.canceled() {
			self.shared.stop();
		}
		let errors = stderr.map(Drain::start);
		let mut pairs = Vec::new();
		let mut ended = None;
		thread::scope(|scope| {
			if let (Some(mut sink), Some(source)) = (stdin, input) {
				let fed = stencil_thread::Builder::new("tern-setup-stdin", stencil_thread::Qos::User)
					.spawn_scoped(scope, move || {
						let _ = io::copy(source, &mut sink);
					});
				if let Err(error) = fed {
					tracing::warn!(%error, "cannot start the setup stdin feeder");
				}
			}
			if let Some(stdout) = stdout {
				for line in BufReader::new(stdout).split(b'\n') {
					let Ok(line) = line else {
						break;
					};
					let line = String::from_utf8_lossy(&line);
					if let Some((key, value)) = line
						.trim_end_matches('\r')
						.strip_prefix('@')
						.and_then(|l| l.split_once('='))
					{
						if ending == Ending::Said && key == "end" {
							ended = value.parse::<i32>().ok();
							if ended.is_some() {
								break;
							}
							continue;
						}
						on_pair(key, value);
						pairs.push((key.to_owned(), value.to_owned()));
					}
				}
			}
			if ended.is_some() {
				self.shared.finish(END_GRACE);
			}
		});
		// The control master, not the `ssh` just ended, may hold standard
		// error, for as long as the session stays open.
		let stderr = errors.map_or_else(String::new, |errors| errors.text(ended.map(|_| END_GRACE)));
		let child = self.shared.command.lock().take();
		let status = child
			.map(|mut child| child.wait())
			.transpose()
			.map_err(|e| {
				Halt::failed(
					step,
					stencil_i18n::tr!("daemon.remote_setup.ssh_2", e = stencil_i18n::Arg::display(&e),),
				)
			})?;
		self.shared.check()?;
		let status = status.ok_or(Halt::Canceled)?;
		let status = ended.map_or(status, exit_status);
		tracing::debug!(?step, code = status.code(), "remote command ended");
		Ok(Ran { status, pairs, stderr })
	}

	/// Runs `body` there with `/bin/sh`, `vars` set (quoted) first.
	fn script(
		&self,
		step: SetupStep,
		vars: &[(&str, &str)],
		body: &str,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		let mut text = String::new();
		for (name, value) in vars {
			let _ = writeln!(text, "{name}={}", quote(value));
		}
		text.push_str(body);
		let mut bytes = text.as_bytes();
		self.run(step, "/bin/sh -s", Some(&mut bytes), on_pair)
	}

	/// Runs `body` there with Windows PowerShell ([`ps_text`]).
	fn powershell(
		&self,
		step: SetupStep,
		vars: &[(&str, &str)],
		body: &str,
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		let text = ps_text(vars, body);
		let mut bytes = text.as_bytes();
		self.run(step, &encoded(&bootstrap(bytes.len())), Some(&mut bytes), on_pair)
	}

	/// Runs [`WIN_SERVICE`] there with `vars` set, until it says it ended.
	fn win_service(
		&self,
		step: SetupStep,
		vars: &[(&str, &str)],
		on_pair: &mut dyn FnMut(&str, &str),
	) -> Result<Ran, Halt> {
		let text = ps_text(vars, WIN_SERVICE);
		let mut bytes = text.as_bytes();
		let command = self.command(&encoded(&bootstrap(bytes.len())));
		self.follow(step, command, Some(&mut bytes), on_pair, Ending::Said)
	}

	/// Runs the install script for `report`'s system with `vars`.
	fn installer(&self, report: &Report, vars: &[(&str, &str)]) -> Result<Ran, Halt> {
		let step = SetupStep::Install;
		if report.windows() {
			self.powershell(step, vars, WIN_INSTALL, &mut |_, _| {})
		} else {
			self.script(step, vars, INSTALL, &mut |_, _| {})
		}
	}

	/// How `step` failed when its command `ran` did not succeed: the
	/// script's own error with what was printed last, else `ssh`'s.
	fn failure(&self, step: SetupStep, ran: &Ran) -> Halt {
		let detail = last_line(&ran.stderr);
		let host = self.host();
		match (ran.get("error"), detail) {
			(Some(error), Some(detail)) => Halt::failed(step, format!("{host}: {error}: {detail}")),
			(Some(error), None) => Halt::failed(step, format!("{host}: {error}")),
			(None, _) if ran.status.code() == Some(255) => self.ssh_failure(step, &ran.stderr),
			(None, Some(detail)) => Halt::failed(step, format!("{host}: {detail}")),
			(None, None) => Halt::failed(
				step,
				stencil_i18n::tr!(
					"daemon.remote_setup.command_failed",
					host = stencil_i18n::Arg::display(&host),
					status = stencil_i18n::Arg::display(&ran.status),
				),
			),
		}
	}

	/// `ssh` itself failed at `step`, printing `stderr`.
	fn ssh_failure(&self, step: SetupStep, stderr: &str) -> Halt {
		let (error, needs_terminal) = classify(stderr, self.interactive, self.host());
		Halt::Failed { step, error, needs_terminal }
	}

	/// What the host is and has.
	fn inspect(&self, emit: &mut dyn FnMut(SetupEvent)) -> Result<Report, Halt> {
		let _span = tracing::debug_span!("remote_setup_inspect").entered();
		let step = SetupStep::Inspect;
		let mut ran = self.script(step, &[], INSPECT, &mut |_, _| {})?;
		let host = self.host();
		if on_windows(ran.get("os"), &ran.stderr) {
			ran = self.powershell(step, &[], WIN_INSPECT, &mut |_, _| {})?;
		} else if sh_never_ran(&ran) {
			// The shell printed nothing of ours in a wording `on_windows`
			// doesn't know (cmd.exe's path-not-found, a localized message):
			// try PowerShell, keeping the first failure if that fails too.
			let windows = self.powershell(step, &[], WIN_INSPECT, &mut |_, _| {})?;
			if windows.status.success() && windows.get("os").is_some() {
				ran = windows;
			}
		}
		if !ran.status.success() || ran.get("os").is_none() {
			return Err(self.failure(step, &ran));
		}
		let report = Report::parse(&ran.pairs);
		let system = format!("{} {}", report.os, report.arch);
		match (report.working(), &report.stale) {
			(Some((path, version)), _) => {
				emit(SetupEvent::Note(stencil_i18n::tr!(
					"daemon.remote_setup.message",
					host = stencil_i18n::Arg::display(&host),
					system = stencil_i18n::Arg::display(&system),
					version = stencil_i18n::Arg::display(&version),
					path = stencil_i18n::Arg::display(&path),
				)));
			},
			(None, Some(stale)) if report.windows() => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_current_one",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, Some(stale)) if report.os == "Darwin" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_current_one_2",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, Some(stale)) => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.too_old_set_up_stays_current",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
				stale = stencil_i18n::Arg::display(&stale),
			))),
			(None, None) => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.no_yet",
				host = stencil_i18n::Arg::display(&host),
				system = stencil_i18n::Arg::display(&system),
			))),
		}
		if report.working().is_none() {
			report.target().map_err(|e| Halt::failed(step, e))?;
		}
		Ok(report)
	}

	/// The `tern` to use there: the one that runs, else a fresh install's.
	fn install(&self, report: &Report, emit: &mut dyn FnMut(SetupEvent)) -> Result<String, Halt> {
		let _span = tracing::debug_span!("remote_setup_install").entered();
		let step = SetupStep::Install;
		let host = self.host();
		if let Some((path, version)) = report.working() {
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.has_already",
				host = stencil_i18n::Arg::display(&host),
				version = stencil_i18n::Arg::display(&version),
			)));
			return Ok(path.to_owned());
		}
		let target = report.target().map_err(|e| Halt::failed(step, e))?;
		let (build, label) = self.build(target)?;
		if let (Some(fetch), Some(hasher)) = (&report.fetch, &report.hasher) {
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.downloading",
				label = stencil_i18n::Arg::display(&label),
				host = stencil_i18n::Arg::display(&host),
			)));
			let vars = [
				("url", build.url.as_str()),
				("sum", &build.sha256),
				("fetch", fetch),
				("hasher", hasher),
			];
			let ran = self.installer(report, &vars)?;
			if ran.status.success() {
				return Ok(installed(&ran, emit));
			}
			if ran.status.code() != Some(FETCH_FAILED) {
				return Err(self.failure(step, &ran));
			}
			let why = last_line(&ran.stderr).unwrap_or("no answer");
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.download_sending_here",
				host = stencil_i18n::Arg::display(&host),
				why = stencil_i18n::Arg::display(&why),
			)));
		}
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.downloading_2",
			label = stencil_i18n::Arg::display(&label),
		)));
		let name = if report.os == "Linux" {
			"tern.tar.gz"
		} else {
			"tern.zip"
		};
		let archive = self.scratch.0.join(name);
		download(&build, &archive, self.shared)?;
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.sending",
			host = stencil_i18n::Arg::display(&host),
		)));
		let mut file = File::open(&archive)
			.map_err(|e| Halt::failed(step, format!("{}: {e}", archive.display())))?;
		let send = if report.windows() {
			let len = file
				.metadata()
				.map_err(|e| Halt::failed(step, format!("{}: {e}", archive.display())))?
				.len();
			encoded(&win_receive(len))
		} else {
			format!("rm -f {STAGED}; cat > {STAGED}")
		};
		let ran = self.run(step, &send, Some(&mut file), &mut |_, _| {})?;
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		let hasher = report.hasher.as_deref().unwrap_or_default();
		let vars = [("url", ""), ("sum", build.sha256.as_str()), ("fetch", ""), ("hasher", hasher)];
		let ran = self.installer(report, &vars)?;
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		Ok(installed(&ran, emit))
	}

	/// The archive to install for `target` and how to name it: the
	/// development override, else the build service's newest.
	fn build(&self, target: &str) -> Result<(Build, String), Halt> {
		let step = SetupStep::Install;
		let overrides = match target {
			"linux-x86_64" => Some((BUILD_URL_X86_64_ENV, BUILD_SHA256_X86_64_ENV)),
			"linux-arm64" => Some((BUILD_URL_ARM64_ENV, BUILD_SHA256_ARM64_ENV)),
			_ => None,
		};
		if let Some((url, sha)) = overrides
			&& let Some(build) = overridden(env::var(url).ok(), env::var(sha).ok())
		{
			return Ok((
				build,
				stencil_i18n::tr!("daemon.remote_setup.development_build",).into_owned(),
			));
		}
		let host = self.host();
		let offer = update::newest(target).map_err(|e| {
			Halt::failed(
				step,
				stencil_i18n::tr!(
					"daemon.remote_setup.get_s_build",
					target = stencil_i18n::Arg::display(&target),
					host = stencil_i18n::Arg::display(&host),
					e = stencil_i18n::Arg::display(&e),
				),
			)
		})?;
		self.shared.check()?;
		let label = format!("Tern {}", offer.release.label());
		Ok((Build { url: offer.download, sha256: offer.sha256 }, label))
	}

	/// Lets this device's key in and starts the service; its host key,
	/// when this user may read it.
	fn serve(
		&self,
		report: &Report,
		tern: &str,
		emit: &mut dyn FnMut(SetupEvent),
	) -> Result<Option<HostKey>, Halt> {
		let _span = tracing::debug_span!("remote_setup_service").entered();
		let step = SetupStep::Service;
		let host = self.host();
		let key = crate::device::key(&stencil_secrets::secrets())
			.map_err(|e| Halt::failed(step, crate::device::unavailable(&e)))?;
		let line = crate::device::public_line(&key);
		let start = Start::plan(report);
		let linger = if report.linger { "yes" } else { "no" };
		let user_systemd = if report.os == "Linux" && report.service == Running::User {
			"yes"
		} else {
			"no"
		};
		let vars = [
			("key", line.as_str()),
			("tern", tern),
			("start", start.name()),
			("linger", linger),
			("user_systemd", user_systemd),
		];
		let mut on_pair = |key: &str, value: &str| match key {
			"authorized" => {
				emit(SetupEvent::Note(stencil_i18n::tr!(
					"daemon.remote_setup.let_device_s_key_into",
					host = stencil_i18n::Arg::display(&host),
				)));
			},
			"unauthorized" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.add_device_s_key_writable_add",
				value = stencil_i18n::Arg::display(&value),
				host = stencil_i18n::Arg::display(&host),
				line = stencil_i18n::Arg::display(&line),
			))),
			"warning" => emit(SetupEvent::Note(value.to_owned())),
			"linger" => emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.stops_s_service_when_you_log",
				host = stencil_i18n::Arg::display(&host),
			))),
			_ => {},
		};
		let ran = if report.windows() {
			self.win_service(step, &vars, &mut on_pair)?
		} else {
			self.script(step, &vars, SERVICE, &mut on_pair)?
		};
		if !ran.status.success() {
			return Err(self.failure(step, &ran));
		}
		// The script falls back to a detached service when systemd's user
		// manager won't answer even lingering.
		let started = ran.get("started").and_then(Start::named).unwrap_or(start);
		emit(SetupEvent::Note(match started {
			Start::Running => stencil_i18n::tr!(
				"daemon.remote_setup.s_service_runs_already",
				host = stencil_i18n::Arg::display(&host),
			),
			Start::System => match &report.stale {
				Some(stale) => format!(
					"{host} runs Tern's system service, and the tern at {stale} is older than setting \
					 up takes: the service keeps serving, and `sudo tern remote update` there brings \
					 it up to date; its access.toml says who may log in"
				),
				None => {
					format!("{host} runs Tern's system service: its access.toml says who may log in")
				},
			},
			Start::Systemd => format!("Started Tern's service on {host}"),
			Start::Launchd => format!(
				"Started Tern's service on {host} without a desktop login. To start it after an \
				 unattended reboot, run `tern remote install --user --at-boot` on the Mac, without \
				 sudo."
			),
			Start::Detached => format!(
				"Started `tern remote serve --user` on {host}; with no service manager there, it \
				 won't start again after a reboot"
			),
			Start::Windows => format!(
				"Started Tern's service on {host}; it starts again when you sign in to Windows there, \
				 whose firewall may keep UDP {DEFAULT_PORT} closed (Tern then reaches it through the \
				 relay)"
			),
		}));
		if let Some(json) = ran.get("hostkey") {
			return serde_json::from_str(json).map(Some).map_err(|_| {
				Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.host_key_answered_something_else",
						host = stencil_i18n::Arg::display(&host),
					),
				)
			});
		}
		let why = ran.get("hostkey-error").unwrap_or_default();
		tracing::info!("remote setup: host key unreadable");
		emit(SetupEvent::Note(stencil_i18n::tr!(
			"daemon.remote_setup.s_host_key_isn_yours_read",
			host = stencil_i18n::Arg::display(&host),
			why = stencil_i18n::Arg::display(&why),
		)));
		Ok(None)
	}

	/// Picks the way there and pins `key` (when known) for it: the first of
	/// `candidates` whose UDP port answers with that key, else (pinned too)
	/// the key's endpoint id, as `user`, through the relay. Without a key the
	/// first that answers at all, pinning nothing.
	fn route(
		&self,
		candidates: Vec<HostSpec>,
		user: Option<&str>,
		key: Option<HostKey>,
		known: &KnownHosts,
		emit: &mut dyn FnMut(SetupEvent),
	) -> Result<HostSpec, Halt> {
		let _span =
			tracing::debug_span!("remote_setup_route", candidates = candidates.len()).entered();
		let step = SetupStep::Route;
		let host = self.host();
		let tried = candidates
			.iter()
			.map(|spec| spec.host.as_str())
			.collect::<Vec<_>>()
			.join(", ");
		let Some(key) = key else {
			return match self.reach(&candidates, None)? {
				Some(spec) => Ok(spec),
				None => Err(Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.s_service_doesn_answer_udp_tried",
						host = stencil_i18n::Arg::display(&host),
						DEFAULT_PORT = stencil_i18n::Arg::display(&DEFAULT_PORT),
						tried = stencil_i18n::Arg::display(&tried),
					),
				)),
			};
		};
		let pin = |spec: &HostSpec| {
			known
				.trust(&spec.authority(), &key.fingerprint)
				.map_err(|e| {
					Halt::failed(
						step,
						stencil_i18n::tr!(
							"daemon.remote_setup.pin_s_key",
							host = stencil_i18n::Arg::display(&host),
							value_1 = stencil_i18n::Arg::display(&(known.path().display())),
							e = stencil_i18n::Arg::display(&e),
						),
					)
				})
		};
		let user = user.map_or_default(|u| format!("{u}@"));
		let by_id = format!("{user}{}", key.endpoint_id)
			.parse::<HostSpec>()
			.ok()
			.filter(|spec| {
				spec
					.endpoint_id()
					.is_some_and(|id| id.fingerprint() == key.fingerprint)
			})
			.ok_or_else(|| {
				Halt::failed(
					step,
					stencil_i18n::tr!(
						"daemon.remote_setup.reported_host_key_doesn_add_up",
						host = stencil_i18n::Arg::display(&host),
					),
				)
			})?;
		pin(&by_id)?;
		if let Some(direct) = self.reach(&candidates, Some(&key.fingerprint))? {
			pin(&direct)?;
			let over = direct
				.host
				.parse::<IpAddr>()
				.ok()
				.and_then(|ip| Interfaces::current().toward(SocketAddr::new(ip, direct.port)))
				.map_or_default(|network| format!(" over {network}"));
			emit(SetupEvent::Note(stencil_i18n::tr!(
				"daemon.remote_setup.udp_reaches",
				DEFAULT_PORT = stencil_i18n::Arg::display(&DEFAULT_PORT),
				host = stencil_i18n::Arg::display(&host),
				host_2 = stencil_i18n::Arg::display(&direct.host),
				over = stencil_i18n::Arg::display(&over),
			)));
			return Ok(direct);
		}
		emit(SetupEvent::Note(if tried.is_empty() {
			format!("Tern reaches {host} through the relay")
		} else {
			format!(
				"UDP {DEFAULT_PORT} doesn't reach Tern's service on {host} (tried {tried}); Tern \
				 reaches it through the relay"
			)
		}));
		Ok(by_id)
	}

	/// The first of `candidates`, in their order, whose UDP port answers
	/// with `fingerprint` (with any key when `None`; an answer with another
	/// key never counts). Probes them all at once, with nothing pinned so
	/// each hangs up before a key is offered.
	fn reach(
		&self,
		candidates: &[HostSpec],
		fingerprint: Option<&str>,
	) -> Result<Option<HostSpec>, Halt> {
		let options = Options {
			known_hosts: self.scratch.0.join("known_hosts"),
			timeout: PROBE_TIMEOUT,
			..Options::default()
		};
		let stop = Arc::new(AtomicBool::new(false));
		let (tx, rx) = flume::unbounded();
		for (at, spec) in candidates.iter().enumerate() {
			let (spec, options, flag, tx) =
				(spec.clone(), options.clone(), Arc::clone(&stop), tx.clone());
			let spawned = stencil_thread::Builder::new("tern-setup-probe", stencil_thread::Qos::User)
				.spawn(move || {
					let _ = tx.send((at, probe(&spec, &options, &flag)));
				});
			if let Err(error) = spawned {
				stop.store(true, Ordering::Relaxed);
				return Err(Halt::failed(
					SetupStep::Route,
					stencil_i18n::tr!(
						"daemon.remote_setup.probe_udp",
						error = stencil_i18n::Arg::display(&error),
					),
				));
			}
		}
		drop(tx);
		let mut answers: Vec<Option<Option<String>>> = vec![None; candidates.len()];
		let outcome = loop {
			if self.shared.canceled() {
				break Err(Halt::Canceled);
			}
			let closed = match rx.recv_timeout(TICK) {
				Ok((at, answer)) => {
					tracing::debug!(at, answered = answer.is_some(), "remote setup probe");
					answers[at] = Some(answer);
					false
				},
				Err(RecvTimeoutError::Timeout) => continue,
				Err(RecvTimeoutError::Disconnected) => true,
			};
			// The best answer so far counts once every better candidate has
			// answered otherwise or not at all.
			let mut pending = false;
			let mut chosen = None;
			for (at, answer) in answers.iter().enumerate() {
				match answer {
					None => {
						pending = true;
						break;
					},
					Some(Some(got)) if fingerprint.is_none_or(|want| want == got) => {
						chosen = Some(at);
						break;
					},
					Some(_) => {},
				}
			}
			if chosen.is_some() || !pending || closed {
				break Ok(chosen.and_then(|at| candidates.get(at).cloned()));
			}
		};
		stop.store(true, Ordering::Relaxed);
		outcome
	}
}

/// The fingerprint the service at `spec` presents over UDP, probing with
/// nothing pinned until it answers, [`PROBE_LIMIT`] passes or `stop` is
/// set; `None` without an answer.
fn probe(spec: &HostSpec, options: &Options, stop: &AtomicBool) -> Option<String> {
	let deadline = Instant::now() + PROBE_LIMIT;
	loop {
		match client::probe(spec, options) {
			Err(ConnectError::UnknownHost { fingerprint }) => return Some(fingerprint),
			Err(ConnectError::Unreachable(_))
				if Instant::now() < deadline && !stop.load(Ordering::Relaxed) =>
			{
				thread::sleep(Duration::from_millis(500));
			},
			Err(error) => {
				tracing::debug!(%error, "remote setup probe got no key");
				return None;
			},
			// Nothing is pinned, so nothing logs in.
			Ok(_) => return None,
		}
	}
}

/// The `tern` the install script reported (`ran`), saying which.
fn installed(ran: &Ran, emit: &mut dyn FnMut(SetupEvent)) -> String {
	let path = ran.get("tern").unwrap_or("~/.local/bin/tern").to_owned();
	let version = ran.get("version").and_then(|v| v.strip_prefix("tern "));
	emit(SetupEvent::Note(match version {
		Some(version) => format!("Installed Tern {} as {path}", version.trim()),
		None => format!("Installed Tern as {path}"),
	}));
	path
}

/// Downloads `build` to `to` here, checking its SHA-256 and the cancel
/// flag.
fn download(build: &Build, to: &Path, shared: &Shared) -> Result<(), Halt> {
	let _span = tracing::debug_span!("remote_setup_download").entered();
	let fail = |error: String| Halt::failed(SetupStep::Install, error);
	let mut response = service::build_http_agent(&build.url, None)
		.get(&build.url)
		.call()
		.map_err(|e| {
			fail(
				stencil_i18n::tr!("daemon.remote_setup.download", e = stencil_i18n::Arg::display(&e),),
			)
		})?;
	let status = response.status().as_u16();
	if status != 200 {
		return Err(fail(stencil_i18n::tr!(
			"daemon.remote_setup.s_download_answered",
			status = stencil_i18n::Arg::display(&status),
		)));
	}
	let mut reader = response
		.body_mut()
		.with_config()
		.limit(ARCHIVE_LIMIT)
		.reader();
	let mut out = File::create(to).map_err(|e| fail(format!("{}: {e}", to.display())))?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0; 256 * 1024];
	loop {
		shared.check()?;
		let n = reader.read(&mut buf).map_err(|e| {
			fail(stencil_i18n::tr!(
				"daemon.remote_setup.s_download_broke_off",
				e = stencil_i18n::Arg::display(&e),
			))
		})?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
		out.write_all(&buf[..n])
			.map_err(|e| fail(format!("{}: {e}", to.display())))?;
	}
	if hex::encode(&hasher.finalize()) != build.sha256 {
		return Err(fail(
			stencil_i18n::tr!("daemon.remote_setup.downloaded_doesn_match_checksum",).into_owned(),
		));
	}
	Ok(())
}

/// The status of a process that exited with `code`.
fn exit_status(code: i32) -> ExitStatus {
	#[cfg(windows)]
	let status = std::os::windows::process::ExitStatusExt::from_raw(code.cast_unsigned());
	#[cfg(unix)]
	let status = std::os::unix::process::ExitStatusExt::from_raw((code & 0xff) << 8);
	status
}

/// The failure to start `ssh` at `step`.
fn spawn_failure(step: SetupStep, error: &io::Error) -> Halt {
	if error.kind() == io::ErrorKind::NotFound {
		Halt::failed(step, stencil_i18n::tr!("daemon.remote_setup.there_s_no_ssh_machine_log"))
	} else {
		Halt::failed(
			step,
			stencil_i18n::tr!(
				"daemon.remote_setup.run_ssh",
				error = stencil_i18n::Arg::display(&error),
			),
		)
	}
}

/// What `ssh`'s failure printing `stderr` means for `host`, and whether a
/// terminal would have let it through (only without one: `interactive`
/// says there was).
fn classify(stderr: &str, interactive: bool, host: &str) -> (String, bool) {
	let lower = stderr.to_ascii_lowercase();
	let has = |s: &str| lower.contains(s);
	if has("remote host identification has changed") {
		let error = format!(
			"{host}'s SSH host key changed since ssh last saw it; if that's expected, remove the old \
			 one with `ssh-keygen -R {host}` and try again"
		);
		(error, false)
	} else if has("host key verification failed") {
		if interactive {
			(format!("ssh couldn't verify {host}'s host key"), false)
		} else {
			(format!("ssh hasn't seen {host}'s host key yet and needs you to confirm it"), true)
		}
	} else if has("could not resolve hostname") {
		(format!("ssh can't find a host named {host}"), false)
	} else if has("connection refused") {
		(format!("{host} refused the SSH connection: is sshd running there, on that port?"), false)
	} else if has("timed out") {
		(format!("{host} didn't answer over SSH"), false)
	} else if has("too many authentication failures") {
		let error = format!(
			"{host} gave up before ssh offered the right key: name it with IdentityFile and \
			 IdentitiesOnly for {host} in ~/.ssh/config"
		);
		(error, false)
	} else if has("permission denied") {
		if !interactive && (has("password") || has("keyboard-interactive")) {
			(format!("{host} wants a password, which ssh asks for only in a terminal"), true)
		} else {
			let error = format!(
				"{host} didn't accept your SSH keys: add yours to ~/.ssh/authorized_keys there, or \
				 load it into ssh-agent"
			);
			(error, false)
		}
	} else {
		let error = last_line(stderr)
			.map_or_else(|| format!("ssh couldn't log in to {host}"), |line| format!("ssh: {line}"));
		(error, false)
	}
}

/// The last line of `text` worth showing: trimmed, not empty, not one of
/// `ssh`'s warnings, without `ssh: `.
fn last_line(text: &str) -> Option<&str> {
	text
		.lines()
		.map(str::trim)
		.rfind(|line| !line.is_empty() && !line.starts_with("Warning:"))
		.map(|line| line.strip_prefix("ssh: ").unwrap_or(line))
}

/// Whether the host runs Windows, so the Windows scripts set it up: by its
/// `uname -s` (`os`: Git Bash, MSYS2 or Cygwin as the SSH server's shell)
/// or by what its shell printed (`stderr`): Microsoft's OpenSSH runs
/// commands in `cmd.exe` or PowerShell, which have no `/bin/sh`.
fn on_windows(os: Option<&str>, stderr: &str) -> bool {
	let lower = stderr.to_ascii_lowercase();
	os.is_some_and(|os| {
		["MINGW", "MSYS", "CYGWIN", "Windows_NT"]
			.iter()
			.any(|name| os.starts_with(name))
	}) || [
		// cmd.exe
		"is not recognized as an internal or external command",
		// Windows PowerShell, then PowerShell 7
		"is not recognized as the name of a cmdlet",
		"is not recognized as a name of a cmdlet",
	]
	.iter()
	.any(|said| lower.contains(said))
}

/// Whether `/bin/sh -s` never ran [`INSPECT`]: it failed without printing a
/// single `@key=value` line, and not with `ssh`'s own exit code 255.
fn sh_never_ran(ran: &Ran) -> bool {
	!ran.status.success() && ran.pairs.is_empty() && ran.status.code() != Some(255)
}

/// `value` as one POSIX `sh` word.
fn quote(value: &str) -> String {
	format!("'{}'", value.replace('\'', r"'\''"))
}

/// `value` as one PowerShell single-quoted string: each quote doubled,
/// the typographic single quotes PowerShell takes for `'` too.
fn ps_quote(value: &str) -> String {
	let mut out = String::with_capacity(value.len() + 2);
	out.push('\'');
	for c in value.chars() {
		out.push(c);
		if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
			out.push(c);
		}
	}
	out.push('\'');
	out
}

/// A Windows script to feed [`bootstrap`]: [`WIN_PRELUDE`], `vars` set
/// (quoted), then `body`.
fn ps_text(vars: &[(&str, &str)], body: &str) -> String {
	let mut text = String::from(WIN_PRELUDE);
	for (name, value) in vars {
		let _ = writeln!(text, "${name} = {}", ps_quote(value));
	}
	text.push_str(body);
	text
}

/// The command that has Windows PowerShell run `script`, whichever shell
/// runs the command: `script` encoded (base64 of UTF-16LE), so the
/// command has no quotes, spaces or characters either shell treats
/// specially in it. `script` turns `$ProgressPreference` off first: an
/// encoded command has PowerShell write progress to standard error as XML,
/// which a failure would show.
fn encoded(script: &str) -> String {
	let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
	format!(
		"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
		STANDARD.encode(utf16)
	)
}

/// `tern remote setup DESTINATION`: the setup on the command line, `ssh`
/// asking on the terminal when there is one; adds the host to the hosts
/// list. The Add remote host dialog's Open in terminal puts `--replaces
/// ADDRESS` first: the saved host this one takes the place of.
pub(super) fn main(args: &[String]) -> ExitCode {
	let (destination, replaces) = match args {
		[destination] => (destination, None),
		[flag, old, destination]
			if flag == "--replaces"
				&& let Ok(old) = old.parse() =>
		{
			(destination, Some(old))
		},
		_ => {
			stencil_trace::errln!("{}", usage());
			return ExitCode::from(2);
		},
	};
	let Some(known_hosts) = super::known_hosts_path() else {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!("daemon.remote_setup.setup_no_config_directory_pin_host",)
		);
		return ExitCode::FAILURE;
	};
	let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
	let options = SetupOptions { interactive, known_hosts };
	let (tx, woken) = flume::bounded(1);
	let setup = match Setup::start(destination, options, stencil_thread::Wake::Channel(tx)) {
		Ok(setup) => setup,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_setup.setup",
					error = stencil_i18n::Arg::display(&error),
				)
			);
			return ExitCode::FAILURE;
		},
	};
	loop {
		let alive = woken.recv().is_ok();
		for event in setup.poll() {
			match event {
				SetupEvent::Step(step) => stencil_trace::outln!("{}…", step.describe()),
				SetupEvent::Note(note) => stencil_trace::outln!("  {note}"),
				SetupEvent::Done(done) => return save(&done, replaces.as_ref()),
				SetupEvent::Failed { error, needs_terminal, .. } => {
					stencil_trace::errln!(
						"{}",
						stencil_i18n::tr!(
							"daemon.remote_setup.setup",
							error = stencil_i18n::Arg::display(&error),
						)
					);
					if needs_terminal {
						stencil_trace::errln!(
							"{}",
							stencil_i18n::tr!(
								"daemon.remote_setup.run_setup_terminal_where_ssh_ask",
								destination = stencil_i18n::Arg::display(&destination),
							)
						);
					}
					return ExitCode::FAILURE;
				},
			}
		}
		if !alive {
			stencil_trace::errln!("{}", stencil_i18n::tr!("daemon.remote_setup.setup_stopped"));
			return ExitCode::FAILURE;
		}
	}
}

/// Adds the host `done` set up to the hosts list under the name typed, in
/// place of `replaces`.
fn save(done: &SetupDone, replaces: Option<&HostSpec>) -> ExitCode {
	let saved = super::add_host(&done.spec)
		.and_then(|()| {
			if done.name == done.spec.to_string() {
				Ok(())
			} else {
				super::rename_host(&done.spec, Some(&done.name))
			}
		})
		.and_then(|()| match replaces {
			Some(old) if *old != done.spec => super::remove_replaced(old, Some(&done.spec)),
			_ => Ok(()),
		});
	if let Err(error) = saved {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_setup.setup_save",
				spec = stencil_i18n::Arg::display(&done.spec),
				error = stencil_i18n::Arg::display(&error),
			)
		);
		return ExitCode::FAILURE;
	}
	stencil_trace::outln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_setup.added_hosts_open_window_check_doctor",
			name = stencil_i18n::Arg::display(&done.name),
			spec = stencil_i18n::Arg::display(&done.spec),
		)
	);
	ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The report the inspect script's `text` makes.
	fn report(text: &str) -> Report {
		let pairs: Vec<(String, String)> = text
			.lines()
			.filter_map(|line| line.strip_prefix('@')?.split_once('='))
			.map(|(k, v)| (k.to_owned(), v.to_owned()))
			.collect();
		Report::parse(&pairs)
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn setup_authorizes_in_the_running_user_services_key_file() {
		const KEY: &str = "ssh-ed25519 a-device-key my-device";
		let dir = tempfile::tempdir().expect("tmp");
		let work = dir.path().canonicalize().expect("work dir");
		let home = work.join("home");
		fs::create_dir(&home).expect("home");
		fs::write(work.join("remote"), "read hold\n").expect("process script");
		let mut process = Command::new("sh")
			.current_dir(&work)
			.args([
				"remote",
				"serve",
				"--user",
				"--authorized-keys",
				"declared keys",
				"--relay",
				"none",
			])
			.stdin(Stdio::piped())
			.spawn()
			.expect("serve process");
		let script = format!("systemctl() {{ printf '%s\\n' {}; }}\n{SERVICE}", process.id());
		let run = || {
			Command::new("sh")
				.args(["-c", &script])
				.env("HOME", &home)
				.env("start", "running")
				.env("user_systemd", "yes")
				.env("key", KEY)
				.env("tern", "true")
				.output()
				.expect("run setup")
		};
		let keys = work.join("declared keys");
		let default = home.join(".ssh/authorized_keys");
		let first = run();
		assert!(first.status.success(), "{first:?}");
		assert_eq!(
			fs::read_to_string(&keys)
				.expect("authorized keys")
				.trim_end(),
			KEY
		);
		assert!(!default.exists());

		// An existing entry with options or another comment is not duplicated.
		let existing = "restrict ssh-ed25519 a-device-key existing-comment\n";
		fs::write(&keys, existing).expect("listed key");
		let repeat = run();
		assert!(repeat.status.success(), "{repeat:?}");
		assert_eq!(fs::read_to_string(&keys).expect("authorized keys"), existing);

		fs::remove_file(&keys).expect("remove file");
		fs::create_dir(&keys).expect("make the destination unappendable");
		let unwritable = run();
		assert!(unwritable.status.success(), "{unwritable:?}");
		let output = String::from_utf8(unwritable.stdout).expect("setup report");
		assert!(
			output
				.lines()
				.any(|line| line == format!("@unauthorized={}", keys.display()))
		);
		assert!(!default.exists());

		drop(process.stdin.take());
		process.wait().expect("close serve process");
	}

	#[test]
	fn a_host_set_up_in_a_terminal_replaces_the_one_that_failed() {
		let dir = tempfile::tempdir().expect("a config directory");
		// SAFETY: nextest runs each test in a process of its own; nothing
		// else reads the environment here.
		unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
		let old: HostSpec = "devbox".parse().expect("a spec");
		let saved = || -> Vec<String> {
			super::super::hosts()
				.iter()
				.map(|h| h.spec.to_string())
				.collect()
		};
		super::super::add_host(&old).expect("saved");
		let done = |spec: &str| SetupDone {
			spec: spec.parse().expect("a spec"),
			name: String::from("devbox"),
		};
		assert_eq!(save(&done("devbox"), Some(&old)), ExitCode::SUCCESS);
		assert_eq!(saved(), ["devbox"], "the same spec stays saved");
		assert_eq!(save(&done("me@devbox"), Some(&old)), ExitCode::SUCCESS);
		assert_eq!(saved(), ["me@devbox"]);
	}

	/// A window saving its hosts at the same time can write back a list it read
	/// before the new address was in it: the old one is then all that is left.
	#[test]
	#[cfg(unix)]
	fn a_new_address_another_save_dropped_does_not_replace_the_old_one() {
		use std::os::unix::fs::FileTypeExt as _;

		let dir = tempfile::tempdir().expect("a config directory");
		// SAFETY: nextest runs each test in a process of its own; nothing
		// else reads the environment here.
		unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
		let hosts = dir.path().join("hosts");
		fs::write(&hosts, "devbox\n").expect("a hosts file");
		// The list with the new address goes through a pipe, which then takes
		// the hosts file's place: the next read waits for the window's list.
		let pipe = hosts.with_extension("tmp");
		let made = Command::new("mkfifo").arg(&pipe).status();
		assert!(made.is_ok_and(|status| status.success()), "mkfifo");
		let window = stencil_thread::Builder::new("window", stencil_thread::Qos::User)
			.spawn(move || {
				let added = fs::read_to_string(&pipe).expect("the list with the new address");
				let deadline = Instant::now() + Duration::from_secs(20);
				while !fs::metadata(&hosts).is_ok_and(|m| m.file_type().is_fifo()) {
					assert!(Instant::now() < deadline, "the new address was not saved");
					thread::sleep(Duration::from_millis(1));
				}
				let mut read = File::options()
					.write(true)
					.open(&hosts)
					.expect("the next read");
				let stale = "devbox\nlab\n";
				let written = hosts.with_extension("window");
				fs::write(&written, stale).expect("the window's list");
				fs::rename(&written, &hosts).expect("saved over the new address");
				read.write_all(stale.as_bytes()).expect("the window's list");
				added
			})
			.expect("spawn");

		let old: HostSpec = "devbox".parse().expect("a spec");
		let done =
			SetupDone { spec: "me@devbox".parse().expect("a spec"), name: String::from("devbox") };
		let _ = save(&done, Some(&old));
		let added = window.join().expect("the window");
		assert!(added.contains("me@devbox"), "the new address was saved: {added}");
		let saved: Vec<String> = super::super::hosts()
			.iter()
			.map(|h| h.spec.to_string())
			.collect();
		assert_eq!(saved, ["devbox", "lab"], "the old address stays saved");
	}

	#[test]
	fn destinations_split_user_host_and_ssh_port() {
		let parse = |text| Destination::parse(text).map(|d| (d.target, d.host, d.port));
		assert_eq!(parse(" spark "), Ok((String::from("spark"), String::from("spark"), None)));
		assert_eq!(
			parse("ssh://can@spark.internal:2222"),
			Ok((String::from("can@spark.internal"), String::from("spark.internal"), Some(2222)))
		);
		assert_eq!(
			parse("me@[fe80::1]:22"),
			Ok((String::from("me@fe80::1"), String::from("fe80::1"), Some(22)))
		);
		assert_eq!(parse("fe80::1"), Ok((String::from("fe80::1"), String::from("fe80::1"), None)));
		assert!(parse("-oProxyCommand=x").is_err());
		assert!(parse("-x@host").is_err());
		assert!(parse("spark:0").is_err());
		assert!(parse("two words").is_err());
	}

	#[test]
	fn ssh_g_output_names_the_host_and_user() {
		let text = "user can\nhostname spark.internal\nport 22\nidentityfile ~/.ssh/id_ed25519\n";
		assert_eq!(Effective::parse(text), Effective {
			hostname: Some(String::from("spark.internal")),
			user:     Some(String::from("can")),
			proxied:  false,
		});
		assert!(!Effective::parse("hostname h\nproxycommand none\nproxyjump none\n").proxied);
		let orb =
			"hostname 127.0.0.1\nport 32222\nproxycommand '/Applications/OrbStack.app/x' ssh-proxy\n";
		assert!(Effective::parse(orb).proxied);
		assert!(Effective::parse("hostname 10.0.0.2\nproxyjump bastion\n").proxied);
	}

	#[test]
	fn udp_candidates_skip_a_proxied_name_and_rank_the_hosts_addresses() {
		let addrs = report(
			"@addr=192.168.1.20\n@addr=127.0.0.1\n@addr=fe80::1%en0\n@addr=203.0.113.9\n@addr=fd7a:\
			 115c:a1e0::5\n@addr=100.101.102.103\n@addr=fd00::7\n@addr=169.254.3.3\n@addr=nonsense\n@\
			 addr=100.70.0.9\n",
		)
		.addrs;
		// This machine reaches two of them over a private network; the other
		// CGNAT address is just another address.
		let on_network = |ip: IpAddr| {
			["100.101.102.103", "fd7a:115c:a1e0::5"]
				.iter()
				.any(|a| a.parse::<IpAddr>() == Ok(ip))
		};
		let direct =
			Effective { hostname: Some(String::from("spark.internal")), ..Effective::default() };
		assert_eq!(candidates(&direct, "spark", &addrs, on_network), [
			"spark.internal",
			"100.101.102.103",
			"fd7a:115c:a1e0::5",
			"192.168.1.20",
			"fd00::7",
			"203.0.113.9",
			"100.70.0.9"
		]);
		let proxied =
			Effective { hostname: Some(String::from("127.0.0.1")), proxied: true, ..direct };
		assert_eq!(candidates(&proxied, "orb", &addrs[..1], on_network), ["192.168.1.20"]);
		assert_eq!(candidates(&Effective::default(), "spark", &[], on_network), ["spark"]);
	}

	#[test]
	fn reports_map_to_build_targets() {
		let target = |text: &str| report(text).target();
		assert_eq!(target("@os=Linux\n@arch=aarch64\n@libc=gnu\n"), Ok("linux-arm64"));
		assert_eq!(target("@os=Linux\n@arch=aarch64\n@libc=musl\n"), Ok("linux-musl-arm64"));
		assert_eq!(target("@os=Linux\n@arch=x86_64\n@libc=gnu\n"), Ok("linux-x86_64"));
		assert_eq!(target("@os=Linux\n@arch=amd64\n@libc=musl\n"), Ok("linux-musl-x86_64"));
		assert_eq!(target("@os=Darwin\n@arch=arm64\n@libc=gnu\n"), Ok("macos-arm64"));
		assert_eq!(target("@os=Darwin\n@arch=x86_64\n@libc=gnu\n"), Ok("macos-x86_64"));
		assert_eq!(target("@os=Windows\n@arch=amd64\n"), Ok("windows-x86_64"));
		assert_eq!(target("@os=Windows\n@arch=arm64\n"), Ok("windows-arm64"));
		assert!(target("@os=Windows\n@arch=x86\n").is_err());
		assert!(target("@os=Linux\n@arch=riscv64\n").is_err());
		assert!(target("@os=FreeBSD\n@arch=amd64\n").is_err());
	}

	#[test]
	fn reports_tell_a_tern_that_runs_from_one_that_does_not() {
		let text = "noise=1\n@os=Linux\n@user=can\n@tern=/home/can/.local/bin/tern\n@version=tern \
		            0.5.1 (abc1234)\n@service=user\n@systemd=1\n@linger=yes\n@fetch=curl\n@\
		            hasher=sha256sum\n";
		let got = report(text);
		assert_eq!(got.working(), Some(("/home/can/.local/bin/tern", "0.5.1 (abc1234)")));
		assert_eq!(Start::plan(&got), Start::Running);
		assert!(got.linger);
		assert_eq!(got.fetch.as_deref(), Some("curl"));
		let old = report("@os=Linux\n@stale=/usr/local/bin/tern\n@service=none\n");
		assert_eq!((old.working(), old.stale.as_deref()), (None, Some("/usr/local/bin/tern")));
		assert_eq!(report("@tern=/usr/local/bin/tern\n@version=\n").working(), None);
		assert_eq!(Start::plan(&old), Start::Detached);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=none\n@systemd=1\n")), Start::Systemd);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=none\n@logind=1\n")), Start::Systemd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=none\n")), Start::Launchd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=gui\n")), Start::Launchd);
		assert_eq!(Start::plan(&report("@os=Darwin\n@service=user\n")), Start::Running);
		assert_eq!(Start::plan(&report("@os=Linux\n@service=system\n@systemd=1\n")), Start::System);
	}

	#[test]
	fn windows_reports_name_the_tern_service_and_addresses() {
		let got = report(
			&[
				"Windows PowerShell",
				"@os=Windows",
				"@arch=amd64",
				"@user=can",
				r"@tern=C:\Users\can\AppData\Local\Programs\Tern\tern.com",
				"@version=tern 0.6.0 (abc1234)",
				"@service=user",
				"@addr=192.168.1.20",
				"@addr=fe80::1%12",
				"@fetch=Invoke-WebRequest",
				"@hasher=Get-FileHash",
			]
			.join("\n"),
		);
		assert!(got.windows());
		assert_eq!(got.target(), Ok("windows-x86_64"));
		assert_eq!(
			got.working(),
			Some((r"C:\Users\can\AppData\Local\Programs\Tern\tern.com", "0.6.0 (abc1234)"))
		);
		assert_eq!(got.user, "can");
		assert_eq!(got.addrs, [
			"192.168.1.20".parse::<IpAddr>().unwrap(),
			"fe80::1".parse().unwrap()
		]);
		assert_eq!(Start::plan(&got), Start::Running);
		let fresh = report("@os=Windows\n@arch=arm64\n@stale=C:\\tern\\tern.exe\n@service=none\n");
		assert_eq!((fresh.working(), fresh.stale.as_deref()), (None, Some(r"C:\tern\tern.exe")));
		assert_eq!(Start::plan(&fresh), Start::Windows);
		assert_eq!(Start::named(Start::Windows.name()), Some(Start::Windows));
	}

	#[test]
	fn powershell_literals_double_every_quote_it_takes() {
		assert_eq!(ps_quote("plain"), "'plain'");
		assert_eq!(ps_quote(""), "''");
		assert_eq!(ps_quote("it's $HOME `n"), "'it''s $HOME `n'");
		assert_eq!(ps_quote("a\u{2019}b\u{2018}c"), "'a\u{2019}\u{2019}b\u{2018}\u{2018}c'");
		let text = ps_text(&[("url", "https://x/y?a='1'"), ("sum", "ab")], "Say done 1\n");
		assert!(text.starts_with(WIN_PRELUDE));
		assert!(text.ends_with("$url = 'https://x/y?a=''1'''\n$sum = 'ab'\nSay done 1\n"));
	}

	#[test]
	fn the_powershell_command_decodes_to_its_script() {
		let script = bootstrap(5000);
		assert!(script.contains("New-Object byte[] 5000"));
		let command = encoded(&script);
		let encoded = command
			.strip_prefix(
				"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand ",
			)
			.expect("the command");
		assert!(
			encoded
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
		);
		let bytes = STANDARD.decode(encoded).expect("base64");
		assert_eq!(String::from_utf16le(&bytes).expect("UTF-16"), script);
	}

	#[test]
	fn windows_hosts_are_told_by_their_shell_or_uname() {
		let cmd = "'/bin/sh' is not recognized as an internal or external command,\r\noperable \
		           program or batch file.\r\n";
		assert!(on_windows(None, cmd));
		let powershell = "/bin/sh : The term '/bin/sh' is not recognized as the name of a cmdlet, \
		                  function, script file, or operable program.\r\n";
		assert!(on_windows(None, powershell));
		let pwsh = "The term '/bin/sh' is not recognized as a name of a cmdlet, function, script \
		            file, or executable program.\r\n";
		assert!(on_windows(None, pwsh));
		assert!(on_windows(Some("MINGW64_NT-10.0-22631"), ""));
		assert!(on_windows(Some("CYGWIN_NT-10.0"), ""));
		assert!(on_windows(Some("Windows_NT"), ""));
		assert!(!on_windows(Some("Linux"), ""));
		assert!(!on_windows(None, "sh: 1: uname: not found\n"));
	}

	#[cfg(windows)]
	#[test]
	fn the_login_probe_succeeds_in_windows_shells() {
		let system = PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot")).join("System32");
		for (shell, flag) in
			[("cmd.exe", "/c"), (r"WindowsPowerShell\v1.0\powershell.exe", "-Command")]
		{
			// Without the tools of a Git install on this machine's PATH.
			let status = Command::new(system.join(shell))
				.args([flag, LOGIN_PROBE])
				.env("PATH", &system)
				.stdin(Stdio::null())
				.status()
				.expect("the shell");
			assert!(status.success(), "{shell}: {status}");
		}
	}

	/// What Windows PowerShell prints and exits with, running `script` as
	/// `ssh` has it, `input` after it.
	#[cfg(windows)]
	fn powershell(script: &str, input: &str) -> (String, String, Option<i32>) {
		let command = encoded(script);
		let mut words = command.split(' ');
		let mut child = Command::new(words.next().expect("the program"))
			.args(words)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.expect("PowerShell");
		let mut stdin = child.stdin.take().expect("stdin");
		stdin.write_all(input.as_bytes()).expect("its input");
		drop(stdin);
		let out = child.wait_with_output().expect("its end");
		let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
		(text(&out.stdout), text(&out.stderr), out.status.code())
	}

	#[cfg(windows)]
	#[test]
	fn windows_scripts_say_their_errors_as_text() {
		for (body, said, printed, code) in [
			("Say done yes\n", "@done=yes\n", "", 0),
			("Fail 'no' 3\n", "@error=no\n", "", 3),
			("throw 'boom'\n", "", "boom\r\n", 1),
		] {
			let script = ps_text(&[], body);
			let ran = powershell(&bootstrap(script.len()), &script);
			assert_eq!(ran, (said.to_owned(), printed.to_owned(), Some(code)), "{body}");
		}
	}

	#[cfg(windows)]
	#[test]
	fn an_archive_windows_cannot_take_fails_with_its_reason() {
		let script = win_receive(1);
		assert!(script.contains("$HOME"));
		let (_, printed, code) = powershell(&script.replace("$HOME", r"'C:\no such folder'"), "x");
		assert_eq!(code, Some(1));
		let last = last_line(&printed).expect("a reason");
		assert!(last.contains(r"C:\no such folder\.tern-setup.zip"), "{printed}");
		assert!(!printed.contains("CLIXML"), "{printed}");
	}

	/// Follows an `ssh` that prints `lines` and exits, leaving a process
	/// that holds its output and standard error open for 8 s.
	fn follow(lines: &[&str], ending: Ending) -> (Ran, Duration) {
		let shell = if cfg!(windows) { "cmd" } else { "sh" };
		let mut command = Command::new(shell);
		if cfg!(windows) {
			let echo = lines.join("& echo ");
			let script = format!("start /b ping -n 9 127.0.0.1 & echo oops>&2& echo {echo}");
			command.args(["/d", "/c", &script]);
		} else {
			let echo = lines.join("'; echo '");
			command.args(["-c", &format!("sleep 8 & echo oops >&2; echo '{echo}'")]);
		}
		let shared = Shared::default();
		let destination = Destination::parse("spark").expect("a destination");
		let ssh = Ssh::new(destination, false, &shared).expect("a folder");
		let started = Instant::now();
		let ran = ssh.follow(SetupStep::Service, command, None, &mut |_, _| {}, ending);
		let Ok(ran) = ran else {
			panic!("the setup goes on");
		};
		(ran, started.elapsed())
	}

	#[test]
	fn a_command_that_says_it_ended_is_over_though_its_pipes_stay_open() {
		let (ran, took) = follow(&["@done=yes", "@end=3"], Ending::Said);
		assert!(took < Duration::from_secs(6), "{took:?}");
		assert_eq!(ran.status.code(), Some(3));
		assert_eq!(ran.get("done"), Some("yes"));
		assert_eq!(ran.stderr.trim(), "oops");
	}

	#[test]
	fn only_a_valid_end_of_a_command_that_says_it_counts() {
		let (ran, _) = follow(&["@end=3", "@done=yes"], Ending::Closed);
		assert_eq!((ran.status.code(), ran.get("done")), (Some(0), Some("yes")));
		let (ran, _) = follow(&["@end=soon", "@done=yes"], Ending::Said);
		assert_eq!((ran.status.code(), ran.get("done")), (Some(0), Some("yes")));
	}

	#[cfg(unix)]
	#[test]
	fn windows_path_not_found_still_tries_powershell() {
		use std::os::unix::process::ExitStatusExt as _;
		let ran = |code: i32, pairs: Vec<(String, String)>| Ran {
			status: std::process::ExitStatus::from_raw(code << 8),
			pairs,
			stderr: "The system cannot find the path specified.\r\n".into(),
		};
		assert!(sh_never_ran(&ran(1, Vec::new())));
		assert!(!sh_never_ran(&ran(255, Vec::new())));
		assert!(!sh_never_ran(&ran(1, vec![("os".into(), "Linux".into())])));
	}

	#[test]
	fn ssh_failures_say_what_happened_and_whether_a_terminal_helps() {
		let batch = |text| classify(text, false, "spark");
		assert!(batch("Host key verification failed.\n").1);
		assert!(!classify("Host key verification failed.\n", true, "spark").1);
		assert!(batch("can@spark: Permission denied (publickey,password).\n").1);
		let (error, terminal) = batch("Warning: x\ncan@spark: Permission denied (publickey).\n");
		assert!(error.contains("didn't accept your SSH keys") && !terminal);
		let (error, terminal) =
			batch("ssh: Could not resolve hostname spark: nodename nor servname provided\n");
		assert!(error.contains("can't find a host named spark") && !terminal);
		assert!(
			batch("ssh: connect to host spark port 22: Connection refused\n")
				.0
				.contains("refused")
		);
		assert!(
			batch("ssh: connect to host spark port 22: Operation timed out\n")
				.0
				.contains("didn't answer")
		);
		let changed = "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n";
		assert!(batch(changed).0.contains("ssh-keygen -R spark"));
		assert_eq!(
			batch("Warning: Permanently added 'x'\nssh: something odd\n").0,
			"ssh: something odd"
		);
	}
}
