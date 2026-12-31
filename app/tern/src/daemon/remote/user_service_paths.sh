# Read a running Linux service's arguments, after systemd expands its
# specifiers and applies overrides. Of the user service's, print the key path
# alone for SSH setup, or all three paths, NUL-separated, for host doctor; of
# either service's, its --relay and --relay-ca for host doctor.
user_service_paths() {
	case $1 in '' | 0 | *[!0-9]*) return 1 ;; esac
	xargs -0 sh -c '
		pid=$1
		output=$2
		shift 2
		[ "$#" -ge 3 ] && [ "$2" = remote ] && [ "$3" = serve ] || exit 1
		shift 3
		user=no keys= access= state= relay= ca=
		while [ "$#" -gt 0 ]; do
			case $1 in
			--user) user=yes ;;
			--authorized-keys) shift; keys=${1:?} ;;
			--access) shift; access=${1:?} ;;
			--state-dir) shift; state=${1:?} ;;
			--relay) shift; relay=${1:?} ;;
			--relay-ca) shift; ca=${1:?} ;;
			--listen) shift ;;
			--no-stun | --no-portmap) ;;
			*) exit 1 ;;
			esac
			shift
		done
		absolute() {
			case $1 in
			"" | /*) printf "%s." "$1" ;;
			*) (cd -P "/proc/$pid/cwd" && printf "%s/%s." "$PWD" "$1") ;;
			esac
		}
		if [ "$output" = relay ]; then
			ca=$(absolute "$ca") || exit 1
			printf "%s\0%s\0" "$relay" "${ca%.}"
			exit
		fi
		[ "$user" = yes ] || exit 1
		keys=$(absolute "$keys") || exit 1
		if [ "$output" = keys ]; then
			printf "%s" "${keys%.}"
		else
			access=$(absolute "$access") || exit 1
			state=$(absolute "$state") || exit 1
			printf "%s\0%s\0%s\0" "${keys%.}" "${access%.}" "${state%.}"
		fi
	' sh "$1" "${2:-all}" <"/proc/$1/cmdline"
}
