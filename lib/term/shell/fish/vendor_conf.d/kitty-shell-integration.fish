# The fish half of the terminal's shell integration.
#
# The terminal puts the directory above this file on XDG_DATA_DIRS, which is how
# fish finds it; the first thing to do is put XDG_DATA_DIRS back the way the user
# had it. Setup itself waits for the first prompt, by which time the user's own
# configuration has been read.
#
# What is written to the terminal:
#
#   OSC 133;A          the prompt is starting
#   OSC 133;B          the prompt has been printed
#   OSC 133;C          a command is starting; its output follows
#   OSC 133;D;<status> a command finished with <status>
#   OSC 7              the working directory, as a file:// URL
#   OSC 2              the window title: the directory, or the running command
#   CSI 5 SP q         the cursor is a bar while the prompt is up
#   CSI 2 SP q         the cursor is a block while a command runs
#
# `ssh` becomes a function that carries the terminal's terminfo entry to the
# host (see ../../ssh/ssh.sh), unless the user's configuration defines one.
#
# `tern`'s command line completes through the Tern that started the shell,
# which names itself in TERN_EXE: see ../vendor_completions.d/tern.fish, which
# fish found on XDG_DATA_DIRS as it started. A line that starts with `?` asks
# omp through it: see ../tern-ask.fish.
#
# KITTY_SHELL_INTEGRATION turns each group off with no-prompt-mark, no-cwd,
# no-title, no-cursor and no-ssh. native-prompt=<style> has the prompt drawn
# by the terminal in a preset style, which needs the prompt marks: see
# ../native-prompt.fish. `wsl` says Tern on Windows started the shell in WSL:
# the directory goes as Windows names it (__ksi_wsl_url).
#
# TERN_PATH_PREPEND names directories (a PATH-style list) the terminal wants
# first on PATH: they go first at the first prompt, once the user's
# configuration, which may change PATH, has run. It never reaches the
# programs fish starts.

if set -q KITTY_FISH_XDG_DATA_DIR
	set --local integration_dir "$KITTY_FISH_XDG_DATA_DIR"
	set --erase KITTY_FISH_XDG_DATA_DIR
	if set -q XDG_DATA_DIRS
		set --local kept
		for dir in (string split : -- "$XDG_DATA_DIRS")
			test -n "$dir"; or continue
			test "$dir" = "$integration_dir"; and continue
			set --append kept "$dir"
		end
		if test (count $kept) -gt 0
			set --global --export XDG_DATA_DIRS (string join : -- $kept)
		else
			set --erase --global XDG_DATA_DIRS
		end
	end
end

# The native prompt's width, the variables it reports and the file that
# says its style: read here, and kept from every program fish starts.
set --local npp_columns "$TERN_PROMPT_COLUMNS"
set --local npp_env "$TERN_PROMPT_ENV"
set --local npp_file "$TERN_PROMPT_FILE"
set --erase TERN_PROMPT_COLUMNS TERN_PROMPT_ENV TERN_PROMPT_FILE
set --global __ksi_path_prepend (string split : -- "$TERN_PATH_PREPEND")
set --global __ksi_resume_file "$TERN_RESUME_FILE"
set --erase TERN_PATH_PREPEND TERN_RESUME_FILE

status is-interactive; or return 0
test -n "$KITTY_SHELL_INTEGRATION"; or return 0

# Writes a printf format, whose backslash escapes are interpreted, straight to
# the terminal rather than to stdout, so that a redirected command does not
# swallow the marks. Falls back to stdout when there is no tty.
function __ksi_printf --description "Writes a sequence straight to the terminal"
	printf $argv > /dev/tty 2> /dev/null; or printf $argv
end

# Percent-encodes a path, keeping the separators readable.
function __ksi_url --description "Percent-encodes a path"
	string replace -a '%2F' / -- (string escape --style=url -- "$argv[1]")
end

function __ksi_title --description "Sets the window title"
	test "$__ksi_title_on" = 1; or return 0
	__ksi_printf '\e]2;%s\a' (string replace -ra '[\x00-\x1F\x7F]' '' -- "$argv[1]")
end

# A directory in WSL as Windows names it, in a file URL with no host, percent-
# encoded: a drive's mount as the drive (/mnt/c/x is /C:/x), anything else in
# the distribution's share (//wsl.localhost/<distribution>/home/me).
function __ksi_wsl_url --description "A directory in WSL as Windows names it"
	if string match -qr -- '^/mnt/[a-zA-Z](/|$)' "$argv[1]"
		set --local rest (string sub -s 7 -- "$argv[1]")
		test -n "$rest"; or set rest /
		printf '/%s:%s' (string upper -- (string sub -s 6 -l 1 -- "$argv[1]")) (__ksi_url "$rest")
	else
		printf '//wsl.localhost/%s' (__ksi_url "$__ksi_wsl$argv[1]")
	end
end

function __ksi_report_cwd --description "Reports the working directory"
	test "$__ksi_cwd_on" = 1; or return 0
	if test -n "$__ksi_wsl"
		__ksi_printf '\e]7;file://%s\a' (__ksi_wsl_url "$PWD")
	else
		__ksi_printf '\e]7;file://%s%s\a' $hostname (__ksi_url "$PWD")
	end
end

# fish sets PWD the moment a `cd` succeeds, so `cd dir; and program` reports
# `dir` before the program starts rather than once it is done.
function __ksi_cwd_changed --on-variable PWD --description "Reports a change of the working directory"
	__ksi_report_cwd
end

function __ksi_prompt_start --description "The marks and reports that belong at the start of a prompt"
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;A\a'
	__ksi_report_cwd
	__ksi_title "$PWD"
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[5 q'
end

function __ksi_prompt_end --description "The mark that belongs after the prompt"
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;B\a'
end

# Wraps the prompt so that the mark for its end is written after it rather than
# before it. fish only autoloads its prompt function when the first prompt is
# drawn, so the wrap happens then, and from the second prompt on the marks are
# around the prompt.
function __ksi_wrap_prompt --on-event fish_prompt --description "Wraps the prompt in the terminal's prompt marks"
	# The native prompt is not wrapped: it places the marks itself.
	set -q __npp_mark; and return 0
	functions -q __ksi_original_prompt; and return 0
	functions -q fish_prompt; or return 0
	functions -c fish_prompt __ksi_original_prompt
	function fish_prompt
		__ksi_prompt_start
		__ksi_original_prompt
		__ksi_prompt_end
	end
end

# With `TERN_LENSES=1`, the variables that keep command line `$argv[1]` from
# paging or redrawing its progress, as name/value pairs, so Tern can show its
# output natively. Lines with pipes, lists or redirections get none, nor do
# commands whose lens is off (`TERN_LENSES_OFF`).
function __ksi_hints --description "Pager hints for a command line"
	test "$TERN_LENSES" = 1; or return
	set --local line "$argv[1]"
	if string match -qr '\n' -- "$line"
		# A backslash in a comment does not continue the command.
		string match -qr '(^|[ \t\n])#' -- "$line"; and return
		# Remove backslash-newline continuations, but keep escaped backslash pairs.
		set line (string replace -ra '(?<!\x5c)((?:\x5c\x5c)*)\x5c\n' '$1' -- "$line" | string collect)
	end
	string match -qr '[\n|;&<>]' -- "$line"; and return
	set --local w (string split --no-empty ' ' -- "$line")
	while set -q w[1]
		switch $w[1]
			case sudo env time command nice nohup
				set -e w[1]
				while string match -q -- '-*' $w[1]
					set -e w[1]
				end
			case '*=*'
				string match -qr '^[A-Za-z_][A-Za-z0-9_]*=' -- $w[1]; or break
				set -e w[1]
			case '*'
				break
		end
	end
	set -q w[1]; or return
	set --local prog (string replace -r '.*/' '' -- $w[1])
	set -e w[1]
	set --local hint
	set --local lens
	switch $prog
		case git
			while string match -q -- '-*' $w[1]
				# `git -p log` asks for the pager: leave it be.
				contains -- $w[1] -p --paginate; and return
				contains -- $w[1] -C -c; and set -e w[1]
				set -e w[1]
			end
			if test "$w[1]" = diff
				# An external diff tool (`GIT_EXTERNAL_DIFF` or `diff.external`, as
				# difftastic is set up) prints what no lens reads: git's pager stays.
				if not contains -- --no-ext-diff $w
					set -q GIT_EXTERNAL_DIFF; and test -n "$GIT_EXTERNAL_DIFF"; and return
					set --local external (command git config --get diff.external 2>/dev/null)
					test -n "$external"; and return
				end
				set hint GIT_PAGER cat
				set lens git.diff
			else if contains -- "$w[1]" log show branch tag stash reflog blame shortlog
				set hint GIT_PAGER cat
				set lens git.$w[1]
			else if test "$w[1]" = grep
				set hint GIT_PAGER cat
				set lens search.grep
			else if contains -- "$w[1]" ls-files ls-tree
				set hint GIT_PAGER cat
				set lens git.files
			end
		case jj
			while set -q w[1]; and string match -q -- '-*' $w[1]
				if test "$w[1]" = --
					set -e w[1]
					break
				end
				if contains -- $w[1] -R --repository --at-op --at-operation --config --config-file --color; and set -q w[2]
					set -e w[1]
				end
				set -e w[1]
			end
			if contains -- "$w[1]" st status
				set hint JJ_PAGER cat
				set lens jj.status
			else if contains -- "$w[1]" log diff
				set hint JJ_PAGER cat
				set lens jj.$w[1]
			end
		case gh
			set hint GH_PAGER cat
			switch "$w[1] $w[2]"
				case 'pr list' 'issue list' 'run list' 'repo list' 'release list'
					set lens gh.list
				case 'pr view' 'issue view' 'run view' 'pr checks'
					set lens gh.view
			end
		case man
			set hint MANPAGER cat
			set lens docs.man
		case systemctl journalctl
			set hint SYSTEMD_PAGER cat
			set lens docs.systemd
		case aws
			set hint AWS_PAGER ''
			set lens cloud.json
		case bat
			set hint BAT_PAGING never
			set lens view.file
		case psql
			set hint PSQL_PAGER cat
			set lens view.sql
		case ls
			set hint CLICOLOR 1
			set lens files.ls
		case docker
			if test "$w[1]" = build; or begin; contains -- "$w[1]" compose buildx; and test "$w[2]" = build; end
				set hint BUILDKIT_PROGRESS plain
				set lens docker.build
			end
	end
	set -q hint[1]; or return
	contains -- "$lens" (string split --no-empty ' ' -- "$TERN_LENSES_OFF"); and return
	echo $hint
end

# Pager and progress variables exported for the command that is running, each
# followed by what it was before: `x` exported, `s` set but not exported, `u`
# unset, then the old value.
set --global __ksi_hinted

function __ksi_hint --description "Exports the pager hints for a command line"
	for hint in (__ksi_hints $argv[1])
		set --local pair (string split --max 1 ' ' -- $hint)
		set --local name $pair[1]
		if set -qx $name
			set --append __ksi_hinted $name x "$$name"
		else if set -q $name
			set --append __ksi_hinted $name s "$$name"
		else
			set --append __ksi_hinted $name u ''
		end
		set --global --export $name "$pair[2]"
	end
end

function __ksi_unhint --description "Puts back what the pager hints replaced"
	while set -q __ksi_hinted[3]
		set --local name $__ksi_hinted[1]
		set --erase --global $name
		switch $__ksi_hinted[2]
			case x
				set --global --export $name $__ksi_hinted[3]
			case s
				set --global $name $__ksi_hinted[3]
		end
		set --erase __ksi_hinted[1..3]
	end
end

function __ksi_preexec --on-event fish_preexec --description "Marks the start of a command's output"
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;C;cmdline_url=%s\a' (string escape --style=url -- "$argv[1]")
	__ksi_hint "$argv[1]"
	__ksi_title "$argv[1]"
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[2 q'
end

function __ksi_postexec --on-event fish_postexec --description "Reports how a command ended"
	set --local code $status
	__ksi_unhint
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;D;%s\a' $code
end

set --global __ksi_ssh_script (status dirname)/../../ssh/ssh.sh

function __ksi_acp --description "Runs an ACP agent CLI as an ACP chat through tern acp"
	set --local cli $argv[1]
	if command -q $TERN_ACP
		command $TERN_ACP acp --typed=$cli $argv[2..-1]
	else
		command $cli $argv[2..-1]
	end
end

function __ksi_setup --on-event fish_prompt --description "Turns the integration on after the user's configuration has run"
	functions --erase __ksi_setup
	set --global __ksi_marks_on 1
	set --global __ksi_cwd_on 1
	set --global __ksi_title_on 1
	set --global __ksi_cursor_on 1
	set --local ssh 1
	for flag in (string split ' ' -- "$KITTY_SHELL_INTEGRATION")
		switch $flag
			case no-prompt-mark
				set --global __ksi_marks_on 0
			case no-cwd
				set --global __ksi_cwd_on 0
			case no-title
				set --global __ksi_title_on 0
			case no-cursor
				set --global __ksi_cursor_on 0
			case no-ssh
				set ssh 0
			case wsl
				set --global __ksi_wsl "$WSL_DISTRO_NAME"
		end
	end
	set --erase KITTY_SHELL_INTEGRATION
	# The directories TERN_PATH_PREPEND named, first on PATH in their order
	# and each once.
	set --local first
	for dir in $__ksi_path_prepend
		test -n "$dir"; and not contains -- $dir $first; and set --append first $dir
	end
	set --erase __ksi_path_prepend
	if test (count $first) -gt 0
		set --local rest
		for dir in $PATH
			contains -- $dir $first; or set --append rest $dir
		end
		set --global --export PATH $first $rest
	end
	# `functions -q` loads the user's own from their functions directory.
	if test $ssh = 1; and not functions -q ssh
		function ssh --description "ssh, carrying the terminal's terminfo entry to the host"
			if test -r $__ksi_ssh_script
				command sh $__ksi_ssh_script $argv
			else
				command ssh $argv
			end
		end
	end
	# With `TERN_ACP` set (Tern's executable), ACP agent CLIs open as ACP
	# chats, unless the user defines their own.
	if test -n "$TERN_ACP"
		for cli in claude codex copilot agy vibe opencode pi
			functions -q $cli; or eval "function $cli --wraps $cli; __ksi_acp $cli \$argv; end"
		end
	end
end

# Runs the OSC 7577 resume command stored one-argument-per-line in
# `__ksi_resume_file`, removing the file before executing. The terminal has
# fish call it with `-C`, after the user's configuration and before the first
# prompt, and not from an event handler: fish keeps what a handler runs in its
# own process group, where neither Tern nor job control can tell the program
# from the shell.
function __ksi_resume --description "Runs the command the terminal resumes in this shell"
	functions -q __ksi_setup; and __ksi_setup
	set --local resume_file "$__ksi_resume_file"
	set --erase __ksi_resume_file
	test -r "$resume_file"; or return 0
	set --local args
	# Scope the empty IFS to the read loop: left in scope, it keeps command
	# substitutions below from splitting on newlines.
	begin
		set --local IFS ""
		while read --local --line line
			set --append -- args "$line"
		end < "$resume_file"
	end
	command rm -f -- "$resume_file" 2>/dev/null
	set -q args[1]; or return 0
	set --local resolved (command -s -- $args[1]); or return 0
	set --local cmdline (string join ' ' -- (string escape -- $args))
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;C;cmdline_url=%s\a' (string escape --style=url -- "$cmdline")
	__ksi_hint "$cmdline"
	# Keep the restored title until the resumed program sets its own.
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[2 q'
	# Before the first prompt only `full` gives a command its own group.
	set --local mode interactive
	status is-full-job-control; and set mode full
	status is-no-job-control; and set mode none
	status job-control full
	command $resolved $args[2..-1]
	set --local code $status
	status job-control $mode
	__ksi_unhint
	test "$__ksi_marks_on" = 1; and __ksi_printf '\e]133;D;%s\a' $code
	test "$__ksi_cursor_on" = 1; and __ksi_printf '\e[5 q'
	return $code
end

# The native prompt, in any style (it can change while fish runs): see
# ../native-prompt.fish.
set --local npp_flags (string split ' ' -- "$KITTY_SHELL_INTEGRATION")
set --local npp_style (string replace -rf '^native-prompt=' '' -- $npp_flags)[1]
if test -n "$npp_style"; and not contains -- no-prompt-mark $npp_flags
	source (status dirname)/../native-prompt.fish "$npp_style" "$npp_columns" "$npp_env" "$npp_file"
end

# A line that starts with `?` asks omp: see ../tern-ask.fish.
test -n "$TERN_EXE"; and source (status dirname)/../tern-ask.fish
# Typed ACP CLIs (including aliases, `command`, wrapper functions and paths):
# see ../tern-acp.fish.
test -n "$TERN_ACP"; and source (status dirname)/../tern-acp.fish
# Tab opens Tern's native completion list: see ../tern-complete.fish.
test "$TERN_COMPLETE" = 1; and source (status dirname)/../tern-complete.fish
