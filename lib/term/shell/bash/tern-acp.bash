# Intercepts typed ACP agent CLIs (`claude`, `codex`, `copilot`, `agy`, `vibe`,
# `opencode`, `pi`) at
# Enter so aliases, `command <cli>`, leading `VAR=val` / `env` prefixes, simple
# wrapper functions and absolute paths open in Tern's ACP chat instead of
# bypassing the shell functions in kitty.bash. Sourced by kitty.bash when
# `TERN_ACP` is set (bash 4.4+, outside ble.sh).
#
# When `tern-ask.bash` is also loaded, `__tern_ask_enter` delegates non-`?`
# lines to `__tern_acp_enter`; otherwise this file binds Enter itself with the
# same two-step readline macro. Original lines stay on screen, in history and
# in OSC 133;C verbatim, so alias expansions and secrets never leak.

[[ $- == *i* && -n ${TERN_ACP-} && -z ${BLE_VERSION-} ]] || return 0
(( BASH_VERSINFO[0] > 4 || ( BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4 ) )) || return 0

# Tokenizes `$1` into `_tern_acp_toks` while preserving original quoting.
# Returns 1 if `$1` is empty, multiline, has an unclosed quote/escape, or
# contains an unquoted shell control operator or redirection.
__tern_acp_tokenize() {
	builtin local str="$1"
	builtin local -i i=0 n=${#1} in_sq=0 in_dq=0 esc=0 has_tok=0 comments=0
	builtin local ch cur=''
	_tern_acp_toks=()
	builtin shopt -q interactive_comments && comments=1
	while (( i < n )); do
		ch=${str:i:1}
		(( i++ ))
		if (( in_sq )); then
			cur+=$ch
			[[ $ch == "'" ]] && in_sq=0
		elif (( esc )); then
			cur+=$ch
			esc=0
		elif (( in_dq )); then
			cur+=$ch
			if [[ $ch == '\' ]]; then
				esc=1
			elif [[ $ch == '"' ]]; then
				in_dq=0
			fi
		else
			case $ch in
				' '|$'\t')
					if (( has_tok )); then
						_tern_acp_toks+=("$cur")
						cur=''
						has_tok=0
					fi
					;;
				$'\n'|$'\r'|'|'|'&'|';'|'<'|'>'|'('|')'|'{'|'}')
					return 1
					;;
				'#')
					if (( ! has_tok && comments )); then
						break
					fi
					cur+=$ch
					has_tok=1
					;;
				"'")
					in_sq=1
					cur+="'"
					has_tok=1
					;;
				'"')
					in_dq=1
					cur+='"'
					has_tok=1
					;;
				'\')
					esc=1
					cur+='\'
					has_tok=1
					;;
				*)
					cur+=$ch
					has_tok=1
					;;
			esac
		fi
	done
	(( ! in_sq && ! in_dq && ! esc )) || return 1
	(( has_tok )) && _tern_acp_toks+=("$cur")
	(( ${#_tern_acp_toks[@]} > 0 ))
}

# Unquotes a simple command word `$1` (stripping outer quotes and backslashes)
# into `_tern_acp_word`.
__tern_acp_unquote() {
	builtin local str="$1"
	builtin local -i i=0 n=${#1} in_sq=0 in_dq=0 esc=0
	builtin local ch out=''
	while (( i < n )); do
		ch=${str:i:1}
		(( i++ ))
		if (( in_sq )); then
			if [[ $ch == "'" ]]; then
				in_sq=0
			else
				out+=$ch
			fi
		elif (( esc )); then
			out+=$ch
			esc=0
		elif (( in_dq )); then
			if [[ $ch == '\' ]]; then
				esc=1
			elif [[ $ch == '"' ]]; then
				in_dq=0
			else
				out+=$ch
			fi
		else
			case $ch in
				"'") in_sq=1 ;;
				'"') in_dq=1 ;;
				'\') esc=1 ;;
				*) out+=$ch ;;
			esac
		fi
	done
	_tern_acp_word=$out
}

# Resolves command line `$1` into `_tern_acp_cmd`. Returns 0 when `$1` resolves
# to a built-in agent CLI and needs rewriting; returns 1 to leave it untouched.
__tern_acp_resolve() {
	[[ -n ${TERN_ACP-} ]] && builtin type -P "$TERN_ACP" > /dev/null || return 1
	builtin local -a _tern_acp_toks words envs exp _lines
	builtin local -A seen
	_tern_acp_toks=() words=() envs=() exp=() _lines=() seen=()
	__tern_acp_tokenize "$1" || return 1
	words=("${_tern_acp_toks[@]}")

	builtin local -i no_alias=0 no_func=0 rewrote=0 depth=0 exp_aliases=0 last_i=0
	builtin shopt -q expand_aliases && exp_aliases=1
	builtin local tok body def cmd cli='' _tern_acp_word='' qtern='' rest_joined=''
	while (( ${#words[@]} > 0 )); do
		while (( ${#words[@]} > 0 )) && [[ ${words[0]} =~ ^[A-Za-z_][A-Za-z0-9_]*= ]]; do
			case ${words[0]} in
				'TERN_TSP=0'|'TERN_TSP="0"'|"TERN_TSP='0'") return 1 ;;
			esac
			envs+=("${words[0]}")
			words=("${words[@]:1}")
			rewrote=1
		done
		(( ${#words[@]} > 0 )) || return 1
		tok=${words[0]}

		if [[ $tok == command ]] &&
		   ! { (( ! no_alias && exp_aliases )) && [[ -n ${BASH_ALIASES[command]+x} ]]; }; then
			words=("${words[@]:1}")
			(( ${#words[@]} > 0 )) || return 1
			if [[ ${words[0]} == '--' ]]; then
				words=("${words[@]:1}")
				(( ${#words[@]} > 0 )) || return 1
			elif [[ ${words[0]} == -* ]]; then
				return 1
			fi
			no_alias=1
			no_func=1
			rewrote=1
			continue
		fi

		if [[ $tok == env ]] &&
		   ! { (( ! no_alias && exp_aliases )) && [[ -n ${BASH_ALIASES[env]+x} ]]; } &&
		   ! { (( ! no_func )) && builtin declare -F env > /dev/null; }; then
			words=("${words[@]:1}")
			(( ${#words[@]} > 0 )) || return 1
			[[ ${words[0]} == -* ]] && return 1
			no_alias=1
			no_func=1
			rewrote=1
			continue
		fi

		if (( ! no_alias && exp_aliases && depth < 8 )) && [[ $tok != *[\'\"\\]* ]] &&
		   [[ -n ${BASH_ALIASES[$tok]+x} && -z ${seen[$tok]+x} ]]; then
			body=${BASH_ALIASES[$tok]}
			__tern_acp_tokenize "$body" || return 1
			exp=("${_tern_acp_toks[@]}")
			seen[$tok]=1
			(( depth++ ))
			words=("${exp[@]}" "${words[@]:1}")
			rewrote=1
			continue
		fi

		if (( ! no_func && depth < 8 )) && [[ $tok != *[\'\"\\]* ]] &&
		   [[ -z ${seen[$tok]+x} ]] && builtin declare -F "$tok" > /dev/null; then
			def=$(builtin declare -f "$tok")
			builtin mapfile -t _lines <<< "$def"
			(( ${#_lines[@]} == 4 )) || return 1
			body=${_lines[2]}
			body=${body#"${body%%[![:space:]]*}"}
			body=${body%"${body##*[![:space:]]}"}
			body=${body%;}
			body=${body%"${body##*[![:space:]]}"}
			if [[ $body == "_ksi_acp $tok \"\$@\"" ]]; then
				(( rewrote )) || return 1
				cli=$tok
				words=("${words[@]:1}")
				break
			fi
			__tern_acp_tokenize "$body" || return 1
			exp=("${_tern_acp_toks[@]}")
			last_i=$(( ${#exp[@]} - 1 ))
			case ${exp[$last_i]} in
				'"$@"'|'$@'|'"${@}"'|'${@}')
					exp=("${exp[@]:0:$last_i}")
					(( ${#exp[@]} > 0 )) || return 1
					IFS=' ' rest_joined="${exp[*]}"
					[[ $rest_joined =~ \$([0-9*@#]|\{[0-9*@#]|BASH_ARGV) ]] && return 1
					words=("${exp[@]}" "${words[@]:1}")
					;;
				*)
					(( ${#words[@]} == 1 )) || return 1
					IFS=' ' rest_joined="${exp[*]}"
					[[ $rest_joined =~ \$([0-9*@#]|\{[0-9*@#]|BASH_ARGV) ]] && return 1
					words=("${exp[@]}")
					;;
			esac
			seen[$tok]=1
			(( depth++ ))
			rewrote=1
			continue
		fi

		__tern_acp_unquote "$tok"
		cmd=$_tern_acp_word
		case $cmd in
			claude|codex|copilot|agy|vibe|opencode|pi)
				cli=$cmd
				;;
			# No `vibe`, `opencode` or `pi` by path: the fallback would run the bare
			# name PATH resolves, not the binary an explicit path names.
			/*/claude|/*/codex|/*/copilot|/*/agy)
				cli=${cmd##*/}
				rewrote=1
				;;
			*)
				return 1
				;;
		esac
		words=("${words[@]:1}")
		break
	done

	[[ -n $cli ]] || return 1
	if (( ! rewrote )) && builtin declare -F "$cli" > /dev/null; then
		def=$(builtin declare -f "$cli")
		builtin mapfile -t _lines <<< "$def"
		if (( ${#_lines[@]} == 4 )); then
			body=${_lines[2]}
			body=${body#"${body%%[![:space:]]*}"}
			body=${body%"${body##*[![:space:]]}"}
			[[ $body == "_ksi_acp $cli \"\$@\"" ]] && return 1
		fi
	fi

	builtin printf -v qtern '%q' "$TERN_ACP"
	builtin local IFS=' '
	_tern_acp_cmd="${envs[*]}${envs[*]:+ }builtin command $qtern acp --typed=$cli${words[*]:+ ${words[*]}}"
	return 0
}

# Enter handler for ACP CLI lines (invoked directly or via `__tern_ask_enter`).
__tern_acp_enter() {
	builtin local _tern_acp_cmd=''
	if ! __tern_acp_resolve "$READLINE_LINE"; then
		builtin bind '"\C-x\C-_r": accept-line'
		return 0
	fi
	builtin bind '"\C-x\C-_r": redraw-current-line'
	builtin local line="$READLINE_LINE" prompt=''
	builtin local -i ret=0 exp_aliases=0
	if [[ $line != [[:space:]]* || :${HISTCONTROL-}: != *:ignorespace:* && :${HISTCONTROL-}: != *:ignoreboth:* ]]; then
		builtin history -s -- "$line"
	fi
	prompt=${PS1@P}
	prompt=${prompt##*$'\n'}
	prompt=${prompt//[$'\001\002']/}
	builtin printf '%s%s\n' "$prompt" "$line" > /dev/tty
	(( ${_ksi_marks:-0} )) && _ksi_command_start "$line"
	_ksi_set_title "$line"
	builtin shopt -q expand_aliases && exp_aliases=1
	builtin shopt -u expand_aliases
	builtin eval -- "$_tern_acp_cmd"
	ret=$?
	(( exp_aliases )) && builtin shopt -s expand_aliases
	_ksi_status=$ret
	(( ${_ksi_marks:-0} )) && _ksi_osc "133;D;$ret"
	_ksi_set_title "$PWD"
	if (( ${_ksi_npp:-0} )) && builtin declare -F _npp_state > /dev/null; then
		_npp_status=$ret _npp_pipestatus='' _npp_duration=''
		_npp_state
		_ksi_emit $'\e_npp;s;'"$_npp_r"$'\e\\'
	fi
	READLINE_LINE=''
	READLINE_POINT=0
	return 124
}

# Takes over Enter where it is still bound to accept-line, unless
# `tern-ask.bash` already installed the Enter dispatcher.
if ! builtin declare -F __tern_ask_enter > /dev/null; then
	__tern_acp_install() {
		builtin local keymap key bound
		for keymap in emacs vi-insert vi-command; do
			bound=$(builtin bind -m "$keymap" -p 2>/dev/null)
			for key in '\C-m' '\C-j'; do
				[[ $'\n'$bound$'\n' == *$'\n'"\"$key\": accept-line"$'\n'* ]] || continue
				builtin bind -m "$keymap" -x '"\C-x\C-_q": __tern_acp_enter'
				builtin bind -m "$keymap" '"\C-x\C-_r": accept-line'
				builtin bind -m "$keymap" "\"$key\": \"\\C-x\\C-_q\\C-x\\C-_r\""
			done
		done
	}
	__tern_acp_install
	builtin unset -f __tern_acp_install
fi
