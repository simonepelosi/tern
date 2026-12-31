# Native completion for Tern (protocol: lib/term/src/completion.rs). Sourced by
# the bash integration when the pane has TERN_COMPLETE=1.
#
# Tab runs the completion bash would run for the word before the cursor: the
# command's `complete -F` function (or its other `complete` actions), commands
# in command position, file names otherwise. One candidate, or none, is left
# to readline's own completion, as is an empty word right before another (the
# cursor where a history search left it); with several, the common prefix is
# inserted, the candidates go to the terminal as
#
#   ESC _ cmp;q;<json> ESC \
#
# and the widget waits up to 300 ms for `ESC _ cmp;ok;<id> ESC \`. Without it
# readline completes as before. With it the terminal shows the candidates and
# answers with `cmp;pick;<id>;{"w":…}` (the word becomes the pick, quoted) or
# `cmp;none;<id>;{"q":…}` (the word becomes `q`, the prefix plus what was typed
# while the list was open). A request carries at most 2000 candidates
# (`"more":true` when there are others) and `"find":true`: for one cut short,
# `cmp;find;<id>;{"f":…}` asks for those of all the candidates that the filter
# `f` finds, answered with `ESC _ cmp;found;<json> ESC \` while the wait goes
# on. When the widget stops reading, `cmp;end;<id>` closes any remaining
# lists and tells the host to drop late replies.
#
# Tab becomes a macro of two key sequences: the first runs the widget, the
# second is bound by the widget to readline's completion when readline should
# complete after all, and to a redraw otherwise. Tab is left alone when it is
# bound to anything but readline's completion; `_tern_complete_skip` then says
# why.

[[ $- == *i* && ${TERN_COMPLETE-} == 1 && -z ${TMUX-}${STY-}${ZELLIJ-} ]] || return 0

_tern_complete_skip=''
__tern_cmp_id=0
# What Tab did before: readline's `complete`, `menu-complete`, ….
__tern_cmp_orig=complete

# `$1` as a JSON string, in `REPLY`.
__tern_cmp_json() {
	local s=$1
	s=${s//\\/\\\\}
	s=${s//\"/\\\"}
	s=${s//$'\t'/\\t}
	s=${s//$'\n'/\\n}
	s=${s//$'\r'/\\r}
	REPLY="\"${s//[[:cntrl:]]/}\""
}

# The string field `$2` of the JSON object `$1`, decoded, in `REPLY`.
__tern_cmp_field() {
	local re="\"$2\":[[:space:]]*\"(([^\"\\\\]|\\\\.)*)\""
	REPLY=''
	[[ $1 =~ $re ]] || return 1
	local s=${BASH_REMATCH[1]//\\\"/\"}
	builtin printf -v REPLY '%b' "${s//\\\//\/}"
}

# `$1` without the shell's quoting: quotes and backslashes removed.
__tern_cmp_unquote() {
	local s=$1 out='' c q=''
	local -i i
	for (( i = 0; i < ${#s}; i++ )); do
		c=${s:i:1}
		if [[ $q == "'" ]]; then
			[[ $c == "'" ]] && q='' || out+=$c
		elif [[ $c == '\' ]]; then
			(( i++ ))
			out+=${s:i:1}
		elif [[ -z $q && ( $c == "'" || $c == '"' ) ]]; then
			q=$c
		elif [[ $q == '"' && $c == '"' ]]; then
			q=''
		else
			out+=$c
		fi
	done
	REPLY=$out
}

# Candidate `$1` quoted for the command line, in `REPLY`. The word as typed
# (`$2`) is kept when the candidate extends it, and a leading `~user/` is never
# quoted, so `~` and `$` keep working.
__tern_cmp_quote() {
	local w=$1 typed=$2 head=''
	if [[ -n $typed && $w == "$typed"* ]]; then
		head=$typed
		w=${w:${#typed}}
	elif [[ $w == '~'*/* ]]; then
		head=${w%%/*}/
		w=${w#*/}
	fi
	REPLY=$head
	if [[ -n $w ]]; then
		builtin printf -v w '%q' "$w"
		REPLY+=$w
	fi
}

# The candidates for the word before the cursor, in `__tern_cmp_words`, with
# their kinds in `__tern_cmp_kinds`; the word as typed in `__tern_cmp_cur`.
__tern_cmp_candidates() {
	__tern_cmp_words=() __tern_cmp_kinds=()
	local left=${READLINE_LINE:0:READLINE_POINT}
	# The words of the command the cursor is in, split on unquoted blanks.
	local -a words=()
	local word='' c q='' started=''
	local -i i
	for (( i = 0; i < ${#left}; i++ )); do
		c=${left:i:1}
		if [[ -n $q ]]; then
			word+=$c
			if [[ $q == "'" && $c == "'" ]] || [[ $q == '"' && $c == '"' ]]; then
				q=''
			elif [[ $q == '"' && $c == '\' ]]; then
				(( i++ ))
				word+=${left:i:1}
			fi
		elif [[ $c == '\' ]]; then
			(( i++ ))
			word+=$c${left:i:1}
			started=1
		elif [[ $c == [\'\"] ]]; then
			q=$c
			word+=$c
			started=1
		elif [[ $c == [[:blank:]] ]]; then
			[[ -n $started ]] && words+=("$word")
			word='' started=''
		elif [[ $c == [\;\|\&\(\)] ]]; then
			words=() word='' started=''
		else
			word+=$c
			started=1
		fi
	done
	words+=("$word")
	__tern_cmp_cur=$word
	local cur
	__tern_cmp_unquote "$word"
	cur=$REPLY
	local -a reply=()
	local w
	if (( ${#words[@]} == 1 )) && [[ $cur != */* ]]; then
		local kind
		for kind in alias:a builtin:b function:A\ function command:c; do
			builtin mapfile -t reply < <(\builtin compgen -${kind#*:} -- "$cur" 2>/dev/null)
			for w in "${reply[@]}"; do
				__tern_cmp_words+=("$w")
				__tern_cmp_kinds+=("${kind%%:*}")
			done
		done
	else
		local cmd=${words[0]} spec='' func='' fallback=''
		local -a args=() compgen_args=()
		spec=$(\builtin complete -p -- "$cmd" 2>/dev/null) ||
			spec=$(\builtin complete -p -- "${cmd##*/}" 2>/dev/null) ||
			spec=$(\builtin complete -p -D 2>/dev/null)
		if [[ -n $spec ]]; then
			builtin eval "args=(${spec#complete })"
			builtin unset 'args[${#args[@]}-1]'
			for (( i = 0; i < ${#args[@]}; i++ )); do
				case ${args[i]} in
					-F) func=${args[++i]} ;;
					-C) (( i++ )) ;;
					-o)
						case ${args[++i]} in
							default|bashdefault) fallback=f ;;
							dirnames) fallback=d ;;
						esac
						;;
					-[AGWXPS]) compgen_args+=("${args[i]}" "${args[++i]}") ;;
					-D|-E|-I) ;;
					*) compgen_args+=("${args[i]}") ;;
				esac
			done
		else
			fallback=f
		fi
		COMPREPLY=()
		if [[ -n $func ]]; then
			local COMP_LINE=$READLINE_LINE COMP_POINT=$READLINE_POINT COMP_TYPE=9 COMP_KEY=9
			local -a COMP_WORDS=("${words[@]}")
			local -i COMP_CWORD=$(( ${#words[@]} - 1 ))
			"$func" "$cmd" "$cur" "${words[${#words[@]}-2]}" 2>/dev/null
			# A loader that has just defined the real completion.
			if (( $? == 124 )) && spec=$(\builtin complete -p -- "$cmd" 2>/dev/null) &&
				[[ $spec =~ -F\ ([^ ]+) ]] && [[ ${BASH_REMATCH[1]} != "$func" ]]; then
				COMPREPLY=()
				"${BASH_REMATCH[1]}" "$cmd" "$cur" "${words[${#words[@]}-2]}" 2>/dev/null
			fi
		fi
		reply=("${COMPREPLY[@]}")
		if (( ${#compgen_args[@]} )); then
			builtin mapfile -t -O "${#reply[@]}" reply < <(\builtin compgen "${compgen_args[@]}" -- "$cur" 2>/dev/null)
		fi
		if (( ! ${#reply[@]} )) && [[ -n $fallback ]]; then
			builtin mapfile -t reply < <(\builtin compgen -$fallback -- "$cur" 2>/dev/null)
		fi
		local path
		for w in "${reply[@]}"; do
			# Cobra's completions (docker, kubectl, gh) pad a description after
			# the word when there are several: `images  (List images)`.
			[[ -n $func && $w =~ ^([^[:blank:]]+)[[:blank:]]{2,}\(.*\)$ ]] && w=${BASH_REMATCH[1]}
			# Completion functions add the suffix they want to the word.
			while [[ $w == *[[:blank:]] ]]; do w=${w%?}; done
			[[ -n $w ]] || continue
			path=$w
			[[ $path == '~'* ]] && path=$HOME${path:1}
			if [[ -L $path ]]; then
				__tern_cmp_kinds+=(link)
			elif [[ -d $path ]]; then
				__tern_cmp_kinds+=(dir)
			elif [[ -f $path && -x $path ]]; then
				__tern_cmp_kinds+=(exec)
			elif [[ -e $path ]]; then
				__tern_cmp_kinds+=(file)
			elif [[ $w == -* ]]; then
				__tern_cmp_kinds+=(option)
			elif [[ $w == '$'* ]]; then
				__tern_cmp_kinds+=(env)
			else
				__tern_cmp_kinds+=(other)
			fi
			__tern_cmp_words+=("$w")
		done
	fi
	# One of each, in order.
	local -A seen=()
	local -a keep=() kinds=()
	for (( i = 0; i < ${#__tern_cmp_words[@]}; i++ )); do
		w=${__tern_cmp_words[i]}
		[[ -n ${seen[$w]+x} ]] && continue
		seen[$w]=1
		keep+=("$w")
		kinds+=("${__tern_cmp_kinds[i]}")
	done
	__tern_cmp_words=("${keep[@]}") __tern_cmp_kinds=("${kinds[@]}")
	__tern_cmp_cur_unquoted=$cur
}

# Reads terminal input until the terminal's `cmp` message for the current
# request arrives, leaving what follows `cmp;` in `REPLY`. `$1` is how long to
# wait for input, empty for as long as it takes. Other input is kept in
# `__tern_cmp_typed`; with `$2` set it also ends the wait (status 2). Status 1
# is a timeout.
# Read from readline's input throughout. Reopening /dev/tty for each byte
# on Git Bash can leave the rest of a reply for readline to insert as keys.
__tern_cmp_recv() {
	local c body
	local -a wait=()
	[[ -n $1 ]] && wait=(-t "$1")
	while :; do
		IFS= builtin read -rsn1 -d '' "${wait[@]}" c || return 1
		if [[ $c != $'\e' ]]; then
			__tern_cmp_typed+=$c
			[[ -n $2 ]] && return 2
			continue
		fi
		if ! IFS= builtin read -rsn1 -d '' -t 1 c || [[ $c != _ ]]; then
			__tern_cmp_typed+=$'\e'$c
			[[ -n $2 ]] && return 2
			continue
		fi
		body=''
		while IFS= builtin read -rsn1 -d '' -t 1 c; do
			if [[ $c == $'\e' ]]; then
				IFS= builtin read -rsn1 -d '' -t 1 c
				break
			fi
			body+=$c
		done
		# Anything else, or an answer to an earlier request, is dropped.
		if [[ $body =~ ^cmp\;(ok|pick|none|find)\;$__tern_cmp_id(\;|$) ]]; then
			REPLY=${body#cmp;}
			return 0
		fi
	done
}

# The JSON members `"groups":…,"items":…,"more":…` for the candidates at
# indices `$@`, in `REPLY`: at most 2000 items and about 200 000 bytes, `more`
# true when some were left out.
__tern_cmp_items() {
	local -a items=()
	local item more=false IFS=,
	local -i i size=0
	for i; do
		__tern_cmp_json "${__tern_cmp_words[i]}"
		item="{\"w\":$REPLY,\"k\":\"${__tern_cmp_kinds[i]}\""
		[[ ${__tern_cmp_kinds[i]} == dir ]] && item+=',"s":"/"'
		item+='}'
		if (( ${#items[@]} >= 2000 || size + ${#item} > 199000 )); then
			more=true
			break
		fi
		items+=("$item")
		(( size += ${#item} + 1 ))
	done
	REPLY="\"groups\":[],\"items\":[${items[*]}],\"more\":$more"
}

# Answers the terminal's `find` (its JSON in `$1`) with `cmp;found`: the
# candidates that hold the characters of the filter in order, spaces aside and
# ignoring case, as its list's filter matches them.
__tern_cmp_found() {
	local f='' pat='*' nocase=''
	__tern_cmp_field "$1" f && f=$REPLY
	local -i i
	for (( i = 0; i < ${#f}; i++ )); do
		[[ ${f:i:1} == ' ' ]] || pat+="\\${f:i:1}*"
	done
	local -a hits=()
	builtin shopt -q nocasematch && nocase=1
	builtin shopt -s nocasematch
	for i in "${!__tern_cmp_words[@]}"; do
		[[ ${__tern_cmp_words[i]} == $pat ]] && hits+=("$i")
	done
	[[ -n $nocase ]] || builtin shopt -u nocasematch
	__tern_cmp_json "$f"
	local jf=$REPLY
	__tern_cmp_items "${hits[@]}"
	builtin printf '\e_cmp;found;%s\e\\' "{\"id\":$__tern_cmp_id,\"f\":$jf,$REPLY}" >/dev/tty 2>/dev/null
}

# Replaces the word before the cursor (`__tern_cmp_cur`) with `$1`.
__tern_cmp_put() {
	local left=${READLINE_LINE:0:READLINE_POINT}
	left=${left:0:${#left}-${#__tern_cmp_cur}}$1
	READLINE_LINE=$left${READLINE_LINE:READLINE_POINT}
	READLINE_POINT=${#left}
	__tern_cmp_cur=$1
}

# The first half of Tab.
__tern_complete() {
	local noop='"\C-x\C-_b": redraw-current-line' fallback="\"\\C-x\\C-_b\": $__tern_cmp_orig"
	builtin bind "$fallback"
	# An empty word right before another, as a history search (⌃R) leaves the
	# cursor at the start of its match, is readline's: a pick would run into
	# the word after it.
	local next=${READLINE_LINE:READLINE_POINT:1} prev=''
	(( READLINE_POINT )) && prev=${READLINE_LINE:READLINE_POINT-1:1}
	[[ -n $next && $next != [[:blank:]] && ( -z $prev || $prev == [[:blank:]\;\|\&\(\)] ) ]] && return 0
	__tern_cmp_candidates
	local -i n=${#__tern_cmp_words[@]} i
	(( n > 1 )) || return 0

	# The common prefix goes in first, when it extends the word as typed.
	local lcp=${__tern_cmp_words[0]} w shown=''
	for w in "${__tern_cmp_words[@]:1}"; do
		while [[ -n $lcp && ${w:0:${#lcp}} != "$lcp" ]]; do
			lcp=${lcp:0:${#lcp}-1}
		done
	done
	local cur=$__tern_cmp_cur_unquoted
	if (( ${#lcp} > ${#cur} )) && [[ $lcp == "$cur"* ]]; then
		__tern_cmp_quote "$lcp" "$__tern_cmp_cur"
		local old=$__tern_cmp_cur
		__tern_cmp_put "$REPLY"
		# readline redraws only after this function returns: show the prefix
		# now, so the list opens after it, and take it back before readline
		# redraws.
		if (( READLINE_POINT == ${#READLINE_LINE} )) && [[ $REPLY == "$old"* ]]; then
			shown=${REPLY:${#old}}
			builtin printf '%s' "$shown" >/dev/tty
		fi
	fi

	(( ++__tern_cmp_id ))
	local request members jprefix jline
	__tern_cmp_items "${!__tern_cmp_words[@]}"
	members=$REPLY
	__tern_cmp_json "$__tern_cmp_cur"
	jprefix=$REPLY
	__tern_cmp_json "$READLINE_LINE"
	jline=$REPLY
	local left=${READLINE_LINE:0:READLINE_POINT}
	local -i cursor
	cursor=$(LC_ALL=C; \builtin printf '%s' "${#left}")
	request="{\"v\":1,\"id\":$__tern_cmp_id,\"prefix\":$jprefix,\"line\":$jline,\"cursor\":$cursor,$members,\"find\":true}"
	builtin printf '\e_cmp;q;%s\e\\' "$request" >/dev/tty 2>/dev/null || return 0

	__tern_cmp_typed=''
	local answered=0
	if __tern_cmp_recv 0.3 && [[ $REPLY == ok\;* ]]; then
		builtin bind "$noop"
		while __tern_cmp_recv '' stop; do
			# Older hosts can relay an ack from more than one viewer.
			[[ $REPLY == ok\;* ]] && continue
			if [[ $REPLY != find\;* ]]; then
				answered=1
				break
			fi
			__tern_cmp_found "${REPLY#*;*;}"
		done
	fi
	builtin printf '\e_cmp;end;%s\e\\' "$__tern_cmp_id" >/dev/tty 2>/dev/null
	(( ${#shown} )) && builtin printf '\e[%dD\e[K' "${#shown}" >/dev/tty
	if (( answered )); then
		local json=${REPLY#*;*;}
		case $REPLY in
			pick\;*)
				if __tern_cmp_field "$json" w; then
					w=$REPLY
					__tern_cmp_quote "$w" "$__tern_cmp_cur"
					for (( i = 0; i < n; i++ )); do
						[[ ${__tern_cmp_words[i]} == "$w" ]] || continue
						if [[ ${__tern_cmp_kinds[i]} == dir ]]; then
							REPLY+=/
						elif [[ $REPLY != *[/=:@,] ]]; then
							REPLY+=' '
						fi
						break
					done
					(( i < n )) || REPLY+=' '
					__tern_cmp_put "$REPLY"
				fi
				;;
			none\;*)
				__tern_cmp_field "$json" q && [[ $REPLY != "$__tern_cmp_cur" ]] && __tern_cmp_put "$REPLY"
				;;
		esac
	fi
	# Keys typed before the list opened.
	if [[ -n $__tern_cmp_typed ]]; then
		local typed=${__tern_cmp_typed//[[:cntrl:]]/}
		READLINE_LINE=${READLINE_LINE:0:READLINE_POINT}$typed${READLINE_LINE:READLINE_POINT}
		(( READLINE_POINT += ${#typed} ))
	fi
	return 0
}

# Takes over Tab unless something other than readline's completion has it.
__tern_cmp_install() {
	local tab
	tab=$(builtin bind -p 2>/dev/null | command grep -m1 -F '"\C-i": ')
	tab=${tab#*: }
	if builtin bind -X 2>/dev/null | command grep -q -F -e '"\C-i"' -e '"\t"'; then
		_tern_complete_skip='Tab runs a shell command'
		return 0
	fi
	case $tab in
		complete|menu-complete|complete-into-braces|possible-completions) __tern_cmp_orig=$tab ;;
		*)
			_tern_complete_skip="Tab is bound to ${tab:-nothing}"
			return 0
			;;
	esac
	local keymap
	for keymap in emacs vi-insert; do
		builtin bind -m "$keymap" -x '"\C-x\C-_a": __tern_complete'
		builtin bind -m "$keymap" "\"\\C-x\\C-_b\": $__tern_cmp_orig"
		builtin bind -m "$keymap" '"\C-i": "\C-x\C-_a\C-x\C-_b"'
	done
}
__tern_cmp_install
builtin unset -f __tern_cmp_install
