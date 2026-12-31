# The bash half of the terminal's shell integration.
#
# bash has no hook that runs before its startup files, so the terminal starts it
# as `bash --posix ...` with ENV pointing at this file, which bash reads instead
# of its rc files when it is in POSIX mode. We read the startup files ourselves
# (their names arrive in KITTY_BASH_INJECT and KITTY_BASH_RCFILE, and the
# terminal has already taken them off the command line), leave POSIX mode, and
# then turn the integration on:
#
#   OSC 133;A          the prompt is starting, `k=s` for the continuation prompt
#   OSC 133;B          the prompt has been printed
#   OSC 133;C          a command is starting; its output follows
#   OSC 133;D;<status> a command finished with <status>
#   OSC 7              the working directory, as a file:// URL
#   OSC 2              the window title: the directory, or the running command
#   CSI 5 SP q         the cursor is a bar while the prompt is up
#   CSI 2 SP q         the cursor is a block while a command runs
#
# `ssh` becomes a function that carries the terminal's terminfo entry to the
# host (see ../ssh/ssh.sh), unless the startup files defined one.
#
# `tern`'s command line completes through the Tern that started the shell,
# which names itself in TERN_EXE (see _ksi_tern), and a line that starts with
# `?` asks omp through it (see tern-ask.bash).
#
# KITTY_SHELL_INTEGRATION turns each group off with no-prompt-mark, no-cwd,
# no-title, no-cursor and no-ssh. native-prompt=<style> (with the width of a
# preset's prompt in TERN_PROMPT_COLUMNS, the variables to report in
# TERN_PROMPT_ENV and the file that tells the style later in
# TERN_PROMPT_FILE) has the terminal draw the prompt: see native-prompt.bash,
# next to this file. `wsl` says Tern on Windows started the shell in WSL: the
# directory goes as Windows names it (_ksi_wsl_url), as it does from Git Bash,
# MSYS2 and Cygwin (_ksi_cygwin_url).
#
# TERN_PATH_PREPEND names directories (a PATH-style list) the terminal wants
# first on PATH: they go first once the startup files, which may rebuild PATH,
# have run. It never reaches the shell's children.

[[ $- == *i* ]] || return
[[ -n ${KITTY_SHELL_INTEGRATION-} ]] || return
if [[ -n ${_ksi_loaded-} ]]; then
	builtin unset KITTY_SHELL_INTEGRATION TERN_PROMPT_COLUMNS TERN_PROMPT_ENV TERN_PROMPT_FILE
	builtin unset TERN_PATH_PREPEND TERN_RESUME_FILE
	return
fi
_ksi_loaded=1
# This file's directory: bash holds `BASH_SOURCE` as the path the terminal
# passed in `ENV`, spelled with backslashes on Windows
# (`C:\Users\me\bash\kitty.bash`), where `%/*` finds no `/`. A
# Unix path may hold a literal `\` of its own, so only the Windows spelling
# has its separators rewritten.
_ksi_bash_dir=${BASH_SOURCE[0]}
case ${OSTYPE-} in
	msys* | cygwin*) _ksi_bash_dir=${_ksi_bash_dir//\\//} ;;
esac
_ksi_bash_dir=${_ksi_bash_dir%/*}

_ksi_value=$KITTY_SHELL_INTEGRATION
_ksi_inject=${KITTY_BASH_INJECT-}
_ksi_rcfile=${KITTY_BASH_RCFILE-}
_ksi_posix_env=${KITTY_BASH_POSIX_ENV-}
# The native prompt's width and the variables it reports are the shell's
# alone: no command it runs, the startup files' included, sees them.
_ksi_npp_columns=${TERN_PROMPT_COLUMNS-}
_ksi_npp_env=${TERN_PROMPT_ENV-}
_ksi_npp_file=${TERN_PROMPT_FILE-}
_ksi_path_prepend=${TERN_PATH_PREPEND-}
_ksi_resume_file=${TERN_RESUME_FILE-}
builtin unset KITTY_SHELL_INTEGRATION KITTY_BASH_INJECT KITTY_BASH_RCFILE
builtin unset TERN_PROMPT_COLUMNS TERN_PROMPT_ENV TERN_PROMPT_FILE TERN_PATH_PREPEND TERN_RESUME_FILE
builtin unset KITTY_BASH_POSIX_ENV ENV

_ksi_sourceable() { [[ -f $1 && -r $1 ]]; }

# ble.sh looks for this marker to defer attaching until the prompt hooks are
# installed. Otherwise a ble-attach in a startup file draws an unmarked prompt.
kitty_bash_inject=1
if [[ $_ksi_inject == *posix* ]]; then
	# POSIX mode makes bash read $ENV instead of its startup files, so run that
	# file too, the way bash would have.
	if _ksi_sourceable "$_ksi_posix_env"; then
		builtin source "$_ksi_posix_env"
		builtin export ENV="$_ksi_posix_env"
	fi
else
	builtin set +o posix
	builtin shopt -u inherit_errexit 2>/dev/null
	if [[ -n ${KITTY_BASH_UNEXPORT_HISTFILE-} ]]; then
		builtin export -n HISTFILE
		builtin unset KITTY_BASH_UNEXPORT_HISTFILE
	fi
	if builtin shopt -q login_shell; then
		if [[ $_ksi_inject != *no-profile* ]]; then
			_ksi_sourceable /etc/profile && builtin source /etc/profile
			for _ksi_file in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
				if _ksi_sourceable "$_ksi_file"; then
					builtin source "$_ksi_file"
					break
				fi
			done
		fi
	elif [[ $_ksi_inject != *no-rc* ]]; then
		for _ksi_file in /etc/bash.bashrc /etc/bashrc /etc/bash/bashrc; do
			if _ksi_sourceable "$_ksi_file"; then
				builtin source "$_ksi_file"
				break
			fi
		done
		[[ -n $_ksi_rcfile ]] || _ksi_rcfile=$HOME/.bashrc
		_ksi_sourceable "$_ksi_rcfile" && builtin source "$_ksi_rcfile"
	fi
fi

# bash expands aliases as it reads, and the startup files just read may have
# defined some (`alias local=…`, `alias return=…`): the rest of this file, and
# what it reads, is read with them off. They come back at the end as they were.
# Until they are off, `builtin` is quoted, which keeps `alias builtin=…` out.
# What bash reads again each time it runs it (`$(…)` in a function, the prompt
# command, the trap) is read with the user's aliases on, so its command words
# are quoted too.
_ksi_aliases=-u
\builtin shopt -q expand_aliases && _ksi_aliases=-s
\builtin shopt -u expand_aliases
# The startup files may `set -u`, which this code is not written for: it is
# off while the rest of this file is read (and back on at the end), and while
# the trap and the prompt commands run (`_ksi_nounset_off`).
_ksi_nounset=0
if [[ $- == *u* ]]; then
	_ksi_nounset=1
	builtin set +u
fi
builtin unset -f _ksi_sourceable
builtin unset kitty_bash_inject _ksi_file _ksi_rcfile _ksi_posix_env

# The directories TERN_PATH_PREPEND named go first on PATH, in their order and
# each once, now that the startup files have run.
if [[ -n $_ksi_path_prepend ]]; then
	_ksi_rest=":$PATH:"
	IFS=: builtin read -r -a _ksi_dirs <<< "$_ksi_path_prepend"
	for _ksi_dir in "${_ksi_dirs[@]}"; do
		[[ -n $_ksi_dir ]] || continue
		while [[ $_ksi_rest == *":$_ksi_dir:"* ]]; do
			_ksi_rest=${_ksi_rest/":$_ksi_dir:"/:}
		done
	done
	_ksi_rest=${_ksi_rest#:}
	_ksi_rest=${_ksi_rest%:}
	PATH=$_ksi_path_prepend${_ksi_rest:+:$_ksi_rest}
	builtin unset _ksi_rest _ksi_dirs _ksi_dir
fi
builtin unset _ksi_path_prepend

_ksi_marks=1
_ksi_cwd=1
_ksi_title=1
_ksi_cursor=1
_ksi_ssh=1
_ksi_native_prompt=
# The WSL distribution the shell runs in, under the `wsl` flag.
_ksi_wsl=
for _ksi_flag in $_ksi_value; do
	case $_ksi_flag in
		no-prompt-mark) _ksi_marks=0 ;;
		no-cwd) _ksi_cwd=0 ;;
		no-title) _ksi_title=0 ;;
		no-cursor) _ksi_cursor=0 ;;
		no-ssh) _ksi_ssh=0 ;;
		native-prompt=*) _ksi_native_prompt=${_ksi_flag#*=} ;;
		wsl) _ksi_wsl=${WSL_DISTRO_NAME-} ;;
	esac
done
# 1 in Git Bash, MSYS2 or Cygwin: a shell on Windows that names directories
# as Unix does (/c/x).
_ksi_cygwin=0
case ${OSTYPE-} in msys* | cygwin*) _ksi_cygwin=1 ;; esac
builtin unset _ksi_value _ksi_flag _ksi_inject

# What the trap knows of the command line: 1 while one runs and until the
# prompt command after it, 0 at the prompt, 2 in a prompt command with no
# command to close (startup, an empty line, Ctrl+C, or a syntax error).
_ksi_state=2
# The statuses of the last pipeline, space-separated, as the trap found them
# when the prompt command started.
_ksi_pipestatus=
# 1 once native-prompt.bash is in charge of the prompt.
_ksi_npp=0
_ksi_bar=$'\e[5 q'
_ksi_block=$'\e[2 q'
_ksi_prev_debug=''

# Writes to the terminal rather than to stdout, so that a redirected command
# does not swallow the marks. Falls back to stdout when there is no tty.
_ksi_emit() {
	{ builtin printf '%s' "$1" > /dev/tty; } 2>/dev/null || builtin printf '%s' "$1"
}

# Writes one OSC sequence, whose body is given without the introducer.
_ksi_osc() { _ksi_emit $'\e]'"$1"$'\a'; }

# Percent-encodes a path, keeping the characters that are safe in a URL path.
_ksi_url() {
	builtin local LC_ALL=C text="$1" out='' i ch hex
	for (( i = 0; i < ${#text}; i++ )); do
		ch=${text:i:1}
		case $ch in
			[a-zA-Z0-9/._~-]) out+=$ch ;;
			*)
				builtin printf -v hex '%%%02X' "'$ch"
				out+=$hex
				;;
		esac
	done
	builtin printf '%s' "$out"
}

_ksi_set_title() {
	(( _ksi_title )) || return 0
	_ksi_osc "2;${1//[[:cntrl:]]/}"
}

# The directory last reported, which `_ksi_preexec` compares with.
_ksi_pwd=''

# Drive $1's path $2 as a file URL's path writes it (RFC 8089), percent-
# encoded: drive c's /x is /C:/x.
_ksi_drive_url() {
	builtin local lower=abcdefghijklmnopqrstuvwxyz upper=ABCDEFGHIJKLMNOPQRSTUVWXYZ drive=$1
	if [[ $lower == *"$drive"* ]]; then
		lower=${lower%%"$drive"*}
		drive=${upper:${#lower}:1}
	fi
	builtin printf '/%s:' "$drive"
	_ksi_url "${2:-/}"
}

# A directory in WSL as Windows names it, in a file URL with no host, percent-
# encoded: a drive's mount as the drive (/mnt/c/x is /C:/x), anything else in
# the distribution's share (//wsl.localhost/<distribution>/home/me).
_ksi_wsl_url() {
	if [[ $1 == /mnt/[a-zA-Z] || $1 == /mnt/[a-zA-Z]/* ]]; then
		_ksi_drive_url "${1:5:1}" "${1:6}"
	else
		builtin printf '//wsl.localhost/'
		_ksi_url "$_ksi_wsl$1"
	fi
}

# A directory in Git Bash, MSYS2 or Cygwin as Windows names it, in a file URL's
# path, percent-encoded: a drive's mount as the drive (/c/x, and Cygwin's
# /cygdrive/c/x, are /C:/x), anything else (/tmp, /usr) where cygpath finds it
# in the mount table. A Windows host's Tern, and any window showing its panes
# (a Mac's, where /c/x is a Unix path), read it as Windows does.
_ksi_cygwin_url() {
	if [[ $1 =~ ^(/cygdrive)?/([a-zA-Z])(/.*)?$ ]]; then
		_ksi_drive_url "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}"
		return
	fi
	builtin local windows
	windows=$(builtin command cygpath -m "$1" 2>/dev/null) || windows=$1
	if [[ $windows =~ ^([a-zA-Z]):(/.*)?$ ]]; then
		_ksi_drive_url "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
	else
		_ksi_url "$windows"
	fi
}

_ksi_report_cwd() {
	_ksi_pwd=$PWD
	(( _ksi_cwd )) || return 0
	if [[ -n $_ksi_wsl ]]; then
		_ksi_osc "7;file://$(\_ksi_wsl_url "$PWD")"
	elif (( _ksi_cygwin )); then
		_ksi_osc "7;file://${HOSTNAME:-localhost}$(\_ksi_cygwin_url "$PWD")"
	else
		_ksi_osc "7;file://${HOSTNAME:-localhost}$(\_ksi_url "$PWD")"
	fi
}

# Pager and progress variables exported for the command that is running, each
# followed by what it was before: `x` exported, `s` set but not exported, `u`
# unset, then the old value.
_ksi_hinted=()

# With `TERN_LENSES=1`, the variables that keep command line `$1` from paging
# or redrawing its progress, as name/value pairs in `_ksi_reply`, so Tern can
# show its output natively. Lines with pipes, lists or redirections get none,
# nor do commands whose lens is off (`TERN_LENSES_OFF`).
_ksi_hints() {
	_ksi_reply=()
	[[ ${TERN_LENSES-} == 1 && $1 != *[\|\;\&\<\>]* ]] || return 0
	builtin local -a w
	builtin read -ra w <<< "$1"
	while (( ${#w[@]} )); do
		case ${w[0]} in
			sudo|env|time|command|nice|nohup)
				w=("${w[@]:1}")
				while [[ ${w[0]-} == -* ]]; do w=("${w[@]:1}"); done
				;;
			[[:alpha:]_]*=*) w=("${w[@]:1}") ;;
			*) break ;;
		esac
	done
	builtin local prog=${w[0]-} lens=
	prog=${prog##*/}
	w=("${w[@]:1}")
	case $prog in
		git)
			if [[ -n ${_ksi_git_line-} ]]; then
				_ksi_git_viewed "${w[@]}" && _ksi_reply=(GIT_PAGER cat)
				return 0
			fi
			while [[ ${w[0]-} == -* ]]; do
				# `git -p log` asks for the pager: leave it be.
				[[ ${w[0]} == -p || ${w[0]} == --paginate ]] && return 0
				[[ ${w[0]} == -[Cc] ]] && w=("${w[@]:1}")
				w=("${w[@]:1}")
			done
			case ${w[0]-} in
				diff)
					lens=git.diff
					_ksi_ext_diff "${w[@]:1}" || _ksi_reply=(GIT_PAGER cat) ;;
				log|show|branch|tag|stash|reflog|blame|shortlog)
					lens=git.${w[0]} _ksi_reply=(GIT_PAGER cat) ;;
				grep) lens=search.grep _ksi_reply=(GIT_PAGER cat) ;;
				ls-files|ls-tree) lens=git.files _ksi_reply=(GIT_PAGER cat) ;;
			esac
			;;
		jj)
			while (( ${#w[@]} )) && [[ ${w[0]} == -* ]]; do
				[[ ${w[0]} == -- ]] && { w=("${w[@]:1}"); break; }
				case ${w[0]} in
					-R|--repository|--at-op|--at-operation|--config|--config-file|--color)
						(( ${#w[@]} > 1 )) && w=("${w[@]:1}") ;;
				esac
				w=("${w[@]:1}")
			done
			case ${w[0]-} in
				st|status) lens=jj.status _ksi_reply=(JJ_PAGER cat) ;;
				log|diff) lens=jj.${w[0]} _ksi_reply=(JJ_PAGER cat) ;;
			esac
			;;
		gh)
			_ksi_reply=(GH_PAGER cat)
			case "${w[0]-} ${w[1]-}" in
				'pr list'|'issue list'|'run list'|'repo list'|'release list') lens=gh.list ;;
				'pr view'|'issue view'|'run view'|'pr checks') lens=gh.view ;;
			esac
			;;
		man) lens=docs.man _ksi_reply=(MANPAGER cat) ;;
		systemctl|journalctl) lens=docs.systemd _ksi_reply=(SYSTEMD_PAGER cat) ;;
		aws) lens=cloud.json _ksi_reply=(AWS_PAGER '') ;;
		bat) lens=view.file _ksi_reply=(BAT_PAGING never) ;;
		psql) lens=view.sql _ksi_reply=(PSQL_PAGER cat) ;;
		ls) lens=files.ls _ksi_reply=(CLICOLOR 1) ;;
		docker)
			if [[ ${w[0]-} == build || ( ( ${w[0]-} == compose || ${w[0]-} == buildx ) && ${w[1]-} == build ) ]]; then
				lens=docker.build _ksi_reply=(BUILDKIT_PROGRESS plain)
			fi
			;;
	esac
	[[ -z $lens || " ${TERN_LENSES_OFF-} " != *" $lens "* ]] || _ksi_reply=()
}

# Whether `git diff` with arguments `$@` runs an external diff tool
# (`GIT_EXTERNAL_DIFF` or `diff.external`, as difftastic is set up): no lens
# reads what it prints, so git's pager stays.
_ksi_ext_diff() {
	builtin local a
	for a in "$@"; do
		[[ $a == --no-ext-diff ]] && return 1
	done
	[[ -n ${GIT_EXTERNAL_DIFF-} ]] && return 0
	[[ -n $(command git config --get diff.external 2>/dev/null) ]]
}

# Exports the hints for command line `$1`, remembering what they replace.
_ksi_hint() {
	builtin local -a _ksi_reply
	_ksi_hints "$1"
	builtin local i name
	for (( i = 0; i < ${#_ksi_reply[@]}; i += 2 )); do
		name=${_ksi_reply[i]}
		if [[ -z ${!name+x} ]]; then
			_ksi_hinted+=("$name" u '')
		elif [[ $(\builtin declare -p "$name" 2>/dev/null) == 'declare -'*x* ]]; then
			_ksi_hinted+=("$name" x "${!name}")
		else
			_ksi_hinted+=("$name" s "${!name}")
		fi
		builtin export "$name=${_ksi_reply[i + 1]}"
	done
}

# Puts back what the hints replaced.
_ksi_unhint() {
	builtin local i name
	for (( i = 0; i < ${#_ksi_hinted[@]}; i += 3 )); do
		name=${_ksi_hinted[i]}
		builtin unset "$name"
		case ${_ksi_hinted[i + 1]} in
			x) builtin export "$name=${_ksi_hinted[i + 2]}" ;;
			s) builtin printf -v "$name" '%s' "${_ksi_hinted[i + 2]}" ;;
		esac
	done
	_ksi_hinted=()
}

# Runs `$@` with `set -u` off, and turns it back on.
_ksi_nounset_off() {
	builtin set +u
	"$@"
	builtin set -u
}

# Runs before each prompt: close the command that just finished, then say where
# we are and put the bar cursor back. The status is the one the prompt command
# saved first thing, before anything could overwrite it.
_ksi_prompt_command() {
	[[ $- != *u* ]] || { _ksi_nounset_off _ksi_prompt_command; return 0; }
	(( ! _ksi_npp )) || _npp_begin
	_ksi_unhint
	if [[ $_ksi_state == 1 ]] && (( _ksi_marks )); then
		_ksi_osc "133;D;$_ksi_status"
	fi
	_ksi_report_cwd
	[[ -n ${_ksi_resume_file-} ]] || _ksi_set_title "$PWD"
	(( _ksi_cursor )) && _ksi_emit "$_ksi_bar"
	return 0
}

# What `history 1` said when the prompt came up, which tells whether bash
# recorded the line typed at it.
_ksi_history=''

# `_ksi_line` = the line the user typed, the way it was typed: bash keeps it as
# the last history entry, since the trap sees only one command of the line at
# a time (`$1`, the one about to run). A line bash does not record (a leading
# blank under HISTCONTROL=ignorespace, a HISTIGNORE match, history off) leaves
# the entry the prompt came up with, an earlier line: the command is then the
# best there is. Unless bash skips a line that repeats the one before it
# (ignoredups, erasedups, `&` in HISTIGNORE) and that entry is the line again:
# it starts with the command, which bash prints in its own spacing, and goes
# on, if it does, with an operator.
_ksi_last_command() {
	builtin local last typed ran=${1//[[:space:]]/}
	# The number, then whitespace, then the line, with no timestamp between
	# them; an empty answer means there is no history.
	last=$(HISTTIMEFORMAT= \builtin history 1)
	_ksi_line=${last#*[[:digit:]]*[[:space:]]}
	_ksi_line=${_ksi_line#"${_ksi_line%%[![:space:]]*}"}
	[[ $last == "$_ksi_history" || -z $_ksi_line ]] || return 0
	typed=${_ksi_line//[[:space:]]/}
	if builtin shopt -qo history && [[ $typed == "$ran" || $typed == "$ran"[\|\&\;]* ]] &&
		[[ ${HISTCONTROL-} == *dups* || ${HISTCONTROL-} == *ignoreboth* || :${HISTIGNORE-}: == *:\&:* ]]; then
		return 0
	fi
	_ksi_line=$1
}

# Command line `$1` with its aliases expanded the way bash expands them, in
# `_ksi_expanded`, or empty when it starts with no alias or aliases are off:
# what the command actually runs, which `gst` alone does not tell the
# terminal. As in bash, the first word of an alias's value is expanded again
# (`alias gd='g diff'` with `alias g=git` runs `git diff`), the word after an
# alias whose value ends in a blank is expanded too (`alias sudo='sudo '`), and
# an alias is not expanded again while its own value is being read
# (`alias ls='ls -F'`). Only the first command of the line is expanded.
_ksi_expand_alias() {
	_ksi_expanded=
	builtin shopt -q expand_aliases || return 0
	# `out` is what is settled, `rest` what is still to be read. The values
	# being read form a stack: each alias's name, where its value ends (as the
	# length `rest` has left then) and whether its value ended in a blank.
	builtin local out='' rest="$1" word value lead i in_use
	builtin local -i check=1 expanded=0 steps=0
	builtin local -a names ends blanks
	while (( steps++ < 64 )); do
		lead=${rest%%[![:space:]]*}
		[[ -z $out ]] || out+=$lead
		rest=${rest#"$lead"}
		# The values read to their end are done with, and any that ended in a
		# blank has the word after it expanded.
		while (( ${#names[@]} )) && (( ${#rest} <= ends[${#ends[@]} - 1] )); do
			i=$(( ${#names[@]} - 1 ))
			(( blanks[i] )) && check=1
			builtin unset 'names[i]' 'ends[i]' 'blanks[i]'
		done
		(( check )) || break
		word=${rest%%[[:space:]\;\&\|\(\)\<\>]*}
		# A quoted word is never an alias, and none has these in its name.
		[[ -n $word && $word != *[\'\"\\\$\`]* ]] || break
		# The command's word comes after its assignments.
		if [[ $word == [[:alpha:]_]*=* && ${word%%=*} != *[![:alnum:]_]* ]]; then
			out+=$word
			rest=${rest#"$word"}
			[[ $rest == [[:space:]]* ]] || break
			continue
		fi
		[[ $word != *=* ]] || break
		in_use=0
		for i in "${names[@]}"; do
			[[ $i == "$word" ]] && in_use=1
		done
		# `alias` prints the value quoted for the shell to read back, which
		# `eval` undoes.
		if (( ! in_use )) && value=$(\builtin alias -- "$word" 2>/dev/null); then
			builtin eval "value=${value#*=}"
			rest=${rest#"$word"}
			names+=("$word")
			ends+=("${#rest}")
			if [[ $value == *[[:blank:]] ]]; then
				blanks+=(1)
				value=${value%"${value##*[![:blank:]]}"}
			else
				blanks+=(0)
			fi
			rest=$value$rest
			expanded=1
			# The value's first word stands where the alias did: it is
			# expanded too.
			continue
		fi
		out+=$word
		rest=${rest#"$word"}
		check=0
		[[ $rest == [[:space:]]* ]] || break
	done
	(( expanded )) && _ksi_expanded=$out$rest
	return 0
}

# git aliases (../git/aliases.sh); without that file there are none.
_ksi_git_alias() { _ksi_git_line=; }
[[ ! -r $_ksi_bash_dir/../git/aliases.sh ]] ||
	builtin source "$_ksi_bash_dir/../git/aliases.sh"

# Reports the start of a command's output, with the command line, shell-quoted
# so that the terminal can show it and run it again, and the line with its
# alias expanded (`$2`) when there is one.
_ksi_command_start() {
	builtin local fmt=$'\e]133;C;cmdline=%q\a'
	builtin local -a args
	args=("$1")
	if [[ -n ${2-} && $2 != "$1" ]]; then
		fmt=$'\e]133;C;cmdline=%q;cmdline_expanded=%q\a'
		args+=("$2")
	fi
	builtin printf "$fmt" "${args[@]}" > /dev/tty 2>/dev/null ||
		builtin printf "$fmt" "${args[@]}"
}

# Whether command `$1` is one of the prompt command's own, which are not the
# user's even when they run once the next command is armed for: frameworks
# add theirs after ours (bash-preexec's `__bp_interactive_mode`).
_ksi_in_prompt_command() {
	builtin local IFS=$'\n' rest command
	rest="${PROMPT_COMMAND[*]}"
	rest=${rest//;/$IFS}$IFS
	while [[ -n $rest ]]; do
		command=${rest%%"$IFS"*}
		rest=${rest#*"$IFS"}
		command=${command#"${command%%[![:space:]]*}"}
		command=${command%"${command##*[![:space:]]}"}
		[[ $command != "$1" ]] || return 0
	done
	return 1
}

# Runs before each command of the command line, which is the only hook bash has
# that runs before its output does. bash has no hook for a change of directory
# either, so every command compares the directory with the one last reported:
# in `cd dir && program` the program's turn reports `dir` before it starts,
# where the prompt would only once it is done.
_ksi_preexec() {
	# The trap saved the pipeline's statuses first, since bash 3.2 forgets them
	# when the trap returns.
	builtin local pipestatus="${_ksi_trap_pipestatus-}"
	[[ $- != *u* ]] || { _ksi_nounset_off _ksi_preexec; return 0; }
	# The trap fires for the prompt command too, and with nothing before it
	# when the line ran no command: then there is no command to report.
	if [[ ${BASH_COMMAND-} == _ksi_status=* ]]; then
		_ksi_pipestatus=$pipestatus
		[[ $_ksi_state != 0 ]] || _ksi_state=2
		return 0
	fi
	[[ $PWD == "$_ksi_pwd" ]] || _ksi_report_cwd
	[[ $_ksi_state == 0 ]] || return 0
	# A key's command (`bind -x`: the native completion's Tab, fzf's keys) runs
	# at the prompt, with the line readline holds in READLINE_LINE (bash 4 and
	# later): the user's line is still to come.
	[[ -z ${READLINE_LINE+x} ]] || return 0
	! _ksi_in_prompt_command "${BASH_COMMAND-}" || return 0
	_ksi_state=1
	if [[ -n $_ksi_prev_debug ]]; then
		builtin eval "$_ksi_prev_debug"
	fi
	builtin local _ksi_line
	_ksi_last_command "${BASH_COMMAND-}"
	_ksi_begin "$_ksi_line"
}

_ksi_begin() {
	[[ $- != *u* ]] || { _ksi_nounset_off _ksi_begin "$1"; return 0; }
	builtin local _ksi_line="$1" _ksi_expanded _ksi_git_line
	_ksi_state=1
	_ksi_expand_alias "$_ksi_line"
	_ksi_git_alias "${_ksi_expanded:-$_ksi_line}"
	(( _ksi_marks )) && _ksi_command_start "$_ksi_line" "${_ksi_git_line:-$_ksi_expanded}"
	_ksi_hint "${_ksi_git_line:-${_ksi_expanded:-$_ksi_line}}"
	_ksi_set_title "$_ksi_line"
	(( _ksi_cursor )) && _ksi_emit "$_ksi_block"
	(( ! _ksi_npp )) || _npp_preexec "$_ksi_line" "$_ksi_expanded"
	return 0
}

# The marks that belong to the prompt are part of it, so that bash writes them
# again whenever it redraws it. `\[` and `\]` keep bash from counting them.
_ksi_mark_prompt() {
	builtin local start=$'\e]133;A\a' end=$'\e]133;B\a' continuation=$'\e]133;A;k=s\a'
	[[ $PS1 == *"$start"* ]] || PS1="\[$start\]$PS1"
	[[ $PS1 == *"$end"* ]] || PS1="$PS1\[$end\]"
	[[ $PS2 == *"$continuation"* ]] || PS2="\[$continuation\]$PS2"
}
(( ! _ksi_marks )) || _ksi_mark_prompt

_ksi_ble=
if [[ -n ${BLE_VERSION-} ]] && builtin declare -F blehook > /dev/null; then
	# PRECMD runs before ble.sh's saved PROMPT_COMMAND. DEBUG would
	# mistake the first simple command in a prompt hook for user input.
	# PREEXEC gets the whole accepted line, even with history disabled.
	_ksi_ble=1
	blehook PREEXEC+='_ksi_begin'
else
	# Chain any trap already installed rather than dropping it.
	_ksi_existing=$(builtin trap -p DEBUG)
	if [[ -n $_ksi_existing ]]; then
		_ksi_existing=${_ksi_existing#trap -- }
		_ksi_existing=${_ksi_existing% DEBUG}
		builtin eval "_ksi_prev_debug=$_ksi_existing"
	fi
	builtin unset _ksi_existing
	builtin trap '_ksi_trap_pipestatus="${PIPESTATUS[*]}" \_ksi_preexec' DEBUG
fi

# Run before the user's own prompt commands, so that the status reported is the
# status of the command that ran rather than of their prompting. `_ksi_status`
# has to be saved by the very first command of the prompt command, before any
# other code has a chance to replace `$?`.
_ksi_status=$?
# bash reads it again at every prompt, with the user's aliases on: the quoted
# words are never aliases. The prompt commands are short and have few blanks:
# bash-preexec rewrites them with extglob patterns whose time grows steeply
# with both (seconds, in bash 3.2, for a guard of `declare -F` and two
# redirections). An error, should the integration's functions be gone, is not
# the user's to see.
_ksi_pc='_ksi_status=$?;\_ksi_prompt_command 2>/dev/null'
_ksi_armed='\_ksi_arm 2>/dev/null'

# The last prompt command: a preset's native prompt sets PS1, after whatever
# the user's prompt commands set, the marks go back into a PS1 those set anew
# (a theme's does at every prompt), and then the next command is armed for,
# only once every prompt command has run since the trap fires for those too.
# Runs the OSC 7577 resume command stored one-argument-per-line in
# `_ksi_resume_file`, removing the file before executing. Resolves bare names
# strictly on `$PATH` (bypassing aliases, functions, and builtins) and passes
# every argument verbatim without shell parsing.
_ksi_resume() {
	builtin local f=${_ksi_resume_file-} line resolved cmdline code
	builtin local -a args
	args=()
	builtin unset _ksi_resume_file
	[[ -n $f && -r $f ]] || { _ksi_set_title "$PWD"; builtin return 0; }
	while IFS= builtin read -r line; do
		args+=("$line")
	done < "$f"
	builtin command rm -f -- "$f" 2>/dev/null
	(( ${#args[@]} > 0 )) || { _ksi_set_title "$PWD"; builtin return 0; }
	if [[ ${args[0]} == /* ]]; then
		resolved=${args[0]}
	else
		resolved=$(builtin type -P -- "${args[0]}" 2>/dev/null)
	fi
	[[ -n $resolved ]] || { _ksi_set_title "$PWD"; builtin return 0; }
	builtin printf -v cmdline '%q ' "${args[@]}"
	cmdline=${cmdline% }
	(( ! _ksi_marks )) || _ksi_command_start "$cmdline"
	_ksi_hint "$cmdline"
	# Keep the restored title until the resumed program sets its own.
	(( ! _ksi_cursor )) || _ksi_emit "$_ksi_block"
	( builtin exec -a "${args[0]}" -- "$resolved" "${args[@]:1}" )
	code=$?
	_ksi_unhint
	(( ! _ksi_marks )) || _ksi_osc "133;D;$code"
	[[ $PWD == "$_ksi_pwd" ]] || _ksi_report_cwd
	_ksi_set_title "$PWD"
	(( ! _ksi_cursor )) || _ksi_emit "$_ksi_bar"
	_ksi_status=$code
}

_ksi_arm() {
	[[ $- != *u* ]] || { _ksi_nounset_off _ksi_arm; return 0; }
	if [[ -n ${_ksi_resume_file-} ]]; then
		_ksi_resume
	fi
	(( ! _ksi_npp )) || _npp_precmd
	(( ! _ksi_marks )) || _ksi_mark_prompt
	# Only DEBUG needs history to reconstruct the accepted line.
	[[ -n $_ksi_ble ]] || _ksi_history=$(HISTTIMEFORMAT= \builtin history 1)
	_ksi_state=0
}

# The native prompt, in any style (`imported` too: the style may change while
# the shell runs), which needs the marks: the terminal attaches the bar at
# OSC 133;A.
if [[ -n $_ksi_native_prompt ]] && (( _ksi_marks )) &&
	[[ -r $_ksi_bash_dir/native-prompt.bash ]]; then
	builtin source "$_ksi_bash_dir/native-prompt.bash"
fi
builtin unset _ksi_native_prompt _ksi_npp_columns _ksi_npp_env _ksi_npp_file
# The parts go on lines of their own: the user's prompt command may end in `;`
# or a comment, which `; ` would turn into a syntax error or comment out.
if [[ -z ${PROMPT_COMMAND[*]} ]]; then
	PROMPT_COMMAND=$_ksi_pc$'\n'$_ksi_armed
elif [[ $(builtin declare -p PROMPT_COMMAND 2> /dev/null) == 'declare -a '* ]]; then
	if (( BASH_VERSINFO[0] > 5 || ( BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1 ) )); then
		PROMPT_COMMAND=("$_ksi_pc" "${PROMPT_COMMAND[@]}" "$_ksi_armed")
	else
		# Before 5.1 bash runs only the first element (oh-my-posh sets an
		# array whatever the version).
		PROMPT_COMMAND[0]=$_ksi_pc$'\n'${PROMPT_COMMAND[0]-}$'\n'$_ksi_armed
	fi
else
	PROMPT_COMMAND=$_ksi_pc$'\n'$PROMPT_COMMAND$'\n'$_ksi_armed
fi
builtin unset _ksi_pc _ksi_armed
# ble.sh, once attached (perhaps already, by the startup files), draws the
# prompt from the PS1 and runs the prompt commands it saved as it attached:
# what this file set after that is lost. Its PRECMD hook gets the last
# command's status and may change PS1: the prompt commands run there too
# (once more is harmless: the status is reported once a command ran), and
# put the marks back.
if [[ -n $_ksi_ble ]]; then
	# After each command ble.sh draws its end-of-line mark and moves the
	# cursor before any hook runs, which a command lens reads as interactive
	# output: the command ends before that. ble.sh may define the function
	# only as it attaches, so this is tried again at each prompt.
	_ksi_ble_wrap_eol() {
		builtin declare -F _ksi_ble_adjust_eol > /dev/null && return 0
		builtin local def
		def=$(builtin declare -f ble-edit/exec/.adjust-eol 2> /dev/null) || return 0
		builtin eval "_ksi_ble_adjust_eol() ${def#*$'\n'}"
		ble-edit/exec/.adjust-eol() {
			if [[ $_ksi_state == 1 ]] && (( _ksi_marks )); then
				_ksi_osc "133;D;${_ble_edit_exec_lastexit:-0}"
				_ksi_state=2
			fi
			_ksi_ble_adjust_eol "$@"
		}
	}
	_ksi_ble_wrap_eol
	_ksi_ble_precmd() {
		_ksi_status=$?
		_ksi_ble_wrap_eol
		\_ksi_prompt_command
		\_ksi_arm
	}
	blehook PRECMD+='\_ksi_ble_precmd 2>/dev/null'
fi

# ssh.sh is in ../ssh. A function the startup files defined is kept.
if (( _ksi_ssh )) && ! builtin declare -F ssh > /dev/null; then
	_ksi_ssh_script=$_ksi_bash_dir/../ssh/ssh.sh
	ssh() {
		if [[ -r $_ksi_ssh_script ]]; then
			builtin command sh "$_ksi_ssh_script" "$@"
		else
			builtin command ssh "$@"
		fi
	}
fi
builtin unset _ksi_ssh

# With `TERN_ACP` set (Tern's executable), ACP agent CLIs open as ACP chats
# through `tern acp`, unless the startup files defined a function or alias of
# that name.
if [[ -n ${TERN_ACP-} ]]; then
	_ksi_acp() {
		builtin local cli=$1
		builtin shift
		if builtin type -P "$TERN_ACP" > /dev/null; then
			builtin command "$TERN_ACP" acp "--typed=$cli" "$@"
		else
			builtin command "$cli" "$@"
		fi
	}
	for _ksi_cli in claude codex copilot agy vibe opencode pi; do
		builtin declare -F "$_ksi_cli" > /dev/null || builtin alias "$_ksi_cli" > /dev/null 2>&1 ||
			builtin eval "$_ksi_cli() { _ksi_acp $_ksi_cli \"\$@\"; }"
	done
	builtin unset _ksi_cli
fi

# `tern`'s command line completes through the Tern that started this shell
# (`$TERN_EXE __complete WORD…`, protocol: app/tern/src/completion.rs),
# unless the startup files set a completion for it. Its words go as typed,
# without their outer quotes; candidates that need quoting have readline
# quote them as it does file names.
if [[ -n ${TERN_EXE-} ]] && ! builtin complete -p tern > /dev/null 2>&1; then
	_ksi_tern() {
		builtin local cur="${COMP_WORDS[COMP_CWORD]}" rec word paths='' at='' w
		builtin local -a words
		words=()
		COMPREPLY=()
		for w in "${COMP_WORDS[@]:1:COMP_CWORD-1}"; do
			w=${w#[\"\']}
			words+=("${w%[\"\']}")
		done
		cur=${cur#[\"\']}
		while IFS= builtin read -r rec; do
			case $rec in
				:files) paths=f ;;
				:dirs) paths=d ;;
				':line '*) at=${rec#:line } ;;
				*$'\t'*$'\t'*)
					word=${rec#*$'\t'}
					word=${word%%$'\t'*}
					[[ $word == "$cur"* ]] && COMPREPLY+=("$word")
					;;
			esac
		done < <(\builtin command "$TERN_EXE" __complete "${words[@]}" "$cur" 2> /dev/null)
		if [[ -n $at ]]; then
			# Word N of those given is COMP_WORDS[N+1]; bash-completion
			# completes from there as from the start of a line.
			(( at += 1 ))
			if builtin declare -F _comp_command_offset > /dev/null; then
				_comp_command_offset "$at"
				builtin return
			elif builtin declare -F _command_offset > /dev/null; then
				_command_offset "$at"
				builtin return
			elif (( COMP_CWORD == at )); then
				paths=c
			else
				paths=f
			fi
		fi
		if [[ -n $paths ]]; then
			[[ $paths == c ]] || builtin compopt -o filenames 2> /dev/null
			while IFS= builtin read -r w; do
				COMPREPLY+=("$w")
			done < <(\builtin compgen -"$paths" -- "$cur" 2> /dev/null)
		fi
		for w in "${COMPREPLY[@]}"; do
			if [[ $w == *[[:space:]\"\'\\\$\`\;\&\|\<\>\(\)]* ]]; then
				builtin compopt -o filenames 2> /dev/null
				break
			fi
		done
	}
	builtin complete -F _ksi_tern tern
fi

# A line that starts with `?` asks omp: see tern-ask.bash, next to this file.
[[ -z ${TERN_EXE-} || ! -r $_ksi_bash_dir/tern-ask.bash ]] ||
	builtin source "$_ksi_bash_dir/tern-ask.bash"
# Typed ACP CLIs (including aliases, `command`, wrapper functions and paths):
# see tern-acp.bash, next to this file.
[[ -z ${TERN_ACP-} || ! -r $_ksi_bash_dir/tern-acp.bash ]] ||
	builtin source "$_ksi_bash_dir/tern-acp.bash"
# Tab opens Tern's native completion list: see tern-complete.bash, next to this
# file. It edits the line readline holds, which a key's command can from bash 4
# on: an older bash (macOS's is 3.2) keeps its own completion.
[[ ${TERN_COMPLETE-} != 1 || ${BASH_VERSINFO[0]} -lt 4 || ! -r $_ksi_bash_dir/tern-complete.bash ]] ||
	builtin source "$_ksi_bash_dir/tern-complete.bash"
(( ! _ksi_nounset )) || builtin set -u
builtin unset _ksi_nounset
builtin shopt "$_ksi_aliases" expand_aliases
# Read with the user's aliases on again.
\builtin unset _ksi_aliases
