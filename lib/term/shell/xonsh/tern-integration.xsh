# The xonsh half of the terminal's shell integration.
#
# The terminal starts xonsh with `--rc <this file>`, which xonsh reads instead
# of the user's own run control files ($XONSHRC and $XONSHRC_DIR): this file
# reads those first, as xonsh would have, then sets up what the terminal wants
# to know. What is written to the terminal:
#
#   OSC 133;A          the prompt is starting
#   OSC 133;B          the prompt has been printed
#   OSC 133;C          a command is starting; its output follows, with the
#                      command line (and its alias expanded)
#   OSC 133;D;<status> a command finished with <status>
#   OSC 7              the working directory, as a file:// URL; a drive path is
#                      file://host/C:/dir
#   CSI 5 SP q         the cursor is a bar while the prompt is up
#   CSI 2 SP q         the cursor is a block while a command runs
#
# The window title stays xonsh's own ($TITLE). `ssh` becomes an alias that
# carries the terminal's terminfo entry to the host (see ../ssh/ssh.sh),
# unless the user's run control files define one; Windows has no sh to run it.
# `tern`'s command line completes through the Tern that started the shell,
# which names itself in TERN_EXE, and a line that starts with `?` asks omp
# through it.
#
# readline needs the prompt's end mark in $PROMPT, where it is only while the
# prompt is up: xonsh exports every variable set, and a zsh started from xonsh
# would take $PROMPT for its own.
#
# KITTY_SHELL_INTEGRATION turns each group off with no-prompt-mark, no-cwd,
# no-cursor and no-ssh.
#
# TERN_PATH_PREPEND names directories (a PATH-style list) the terminal wants
# first on $PATH: they go first once the user's run control files, which may
# change it, have run. It never reaches the programs xonsh starts.


def _ksi_setup(rc_file, ctx):
	import os
	import re
	import shlex
	import shutil
	import socket
	import subprocess
	import sys
	import urllib.parse

	from xonsh.built_ins import XSH
	from xonsh.environ import xonshrc_context
	from xonsh.events import events

	env = XSH.env
	flags = str(env.get("KITTY_SHELL_INTEGRATION", "")).split()
	path_first = []
	for entry in str(env.get("TERN_PATH_PREPEND", "")).split(os.pathsep):
		if entry and entry not in path_first:
			path_first.append(entry)
	resume_file = [str(env.get("TERN_RESUME_FILE", ""))]
	# For this shell only: never for the programs it starts.
	for name in (
		"KITTY_SHELL_INTEGRATION",
		"TERN_PROMPT_COLUMNS",
		"TERN_PROMPT_ENV",
		"TERN_PROMPT_FILE",
		"TERN_PATH_PREPEND",
		"TERN_RESUME_FILE",
	):
		if env.is_manually_set(name):
			del env[name]

	# The user's own run control files, which `--rc` kept xonsh from reading;
	# xonsh lists them (`xonfig`) instead of this file once it is done.
	loaded = xonshrc_context(
		rcfiles=env.get("XONSHRC"),
		rcdirs=env.get("XONSHRC_DIR"),
		execer=XSH.execer,
		ctx=ctx,
		env=env,
		login=env.get("XONSH_LOGIN", True),
	)

	@events.on_post_rc
	def _ksi_rc_files(**_):
		XSH.rc_files = list(loaded)

	# The directories TERN_PATH_PREPEND named, first on $PATH in their order
	# and each once, now that the run control files have run.
	if path_first:
		env["PATH"] = path_first + [entry for entry in env["PATH"] if entry not in path_first]

	marks = "no-prompt-mark" not in flags
	cwd = "no-cwd" not in flags
	cursor = "no-cursor" not in flags
	host = socket.gethostname()

	# Writes to the terminal rather than to stdout, so that a redirected
	# command does not swallow the marks. Falls back to stdout when there is
	# no tty, and on Windows, where "/dev/tty" names a file (`C:\dev\tty`).
	def emit(text):
		if os.name == "posix":
			try:
				with open("/dev/tty", "w", encoding="utf-8") as tty:
					tty.write(text)
				return
			except OSError:
				pass
		out = sys.__stdout__
		if out is not None:
			out.write(text)
			out.flush()

	def report_cwd():
		path = str(env.get("PWD") or os.getcwd())
		if os.sep == "\\":
			# C:\dir becomes /C:/dir and \\server\share //server/share.
			path = path.replace("\\", "/")
			if not path.startswith("/"):
				path = "/" + path
		emit("\x1b]7;file://" + host + urllib.parse.quote(path, safe="/") + "\x07")

	# A command line as one shell word, for `cmdline=`.
	def quoted(line):
		return "'" + line.replace("'", "'\\''") + "'"

	# The command line, with its alias expanded when it starts with one (only
	# `cmdline=` carries both; `cmdline_url=` any line).
	def command_mark(line):
		expanded = line
		if line.isprintable():
			try:
				expanded = XSH.aliases.expand_alias(line, len(line) + 1)
			except Exception:
				expanded = line
		if expanded != line and expanded.isprintable():
			return "\x1b]133;C;cmdline=" + quoted(line) + ";cmdline_expanded=" + quoted(expanded) + "\x07"
		return "\x1b]133;C;cmdline_url=" + urllib.parse.quote(line, safe="") + "\x07"

	# With `TERN_LENSES=1`, the variables that keep command line `line` from
	# paging or redrawing its progress, as name/value pairs, so Tern can show
	# its output natively. Lines with pipes, lists or redirections get none,
	# nor do commands whose lens is off (`TERN_LENSES_OFF`).
	assignment = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=")
	wrappers = ("sudo", "env", "time", "command", "nice", "nohup")
	# The lens that reads each git, jj and gh command that gets a hint.
	git_lenses = {
		**{verb: "git." + verb for verb in ("log", "show", "diff", "branch", "tag", "stash", "reflog", "blame", "shortlog")},
		"grep": "search.grep",
		"ls-files": "git.files",
		"ls-tree": "git.files",
	}
	jj_lenses = {"st": "jj.status", "status": "jj.status", "log": "jj.log", "diff": "jj.diff"}
	gh_lenses = {
		**{(group, "list"): "gh.list" for group in ("pr", "issue", "run", "repo", "release")},
		**{(group, "view"): "gh.view" for group in ("pr", "issue", "run")},
		("pr", "checks"): "gh.view",
	}
	simple = {
		"man": ("docs.man", "MANPAGER", "cat"),
		"systemctl": ("docs.systemd", "SYSTEMD_PAGER", "cat"),
		"journalctl": ("docs.systemd", "SYSTEMD_PAGER", "cat"),
		"aws": ("cloud.json", "AWS_PAGER", ""),
		"bat": ("view.file", "BAT_PAGING", "never"),
		"psql": ("view.sql", "PSQL_PAGER", "cat"),
		"ls": ("files.ls", "CLICOLOR", "1"),
	}

	def hints(line):
		off = str(env.get("TERN_LENSES_OFF", "")).split()
		return [(name, value) for lens, name, value in lens_hints(line) if lens not in off]

	# The same with the lens that reads the output, whether it is on or off.
	def lens_hints(line):
		if str(env.get("TERN_LENSES", "")) != "1" or any(c in line for c in "|;&<>"):
			return []
		w = line.split()
		while w and (w[0] in wrappers or assignment.match(w[0])):
			if w.pop(0) in wrappers:
				while w and w[0].startswith("-"):
					w.pop(0)
		if not w:
			return []
		prog = w.pop(0).rsplit("/", 1)[-1]
		if prog == "git":
			while w and w[0].startswith("-"):
				# `git -p log` asks for the pager: leave it be.
				if w[0] in ("-p", "--paginate"):
					return []
				if w.pop(0) in ("-C", "-c") and w:
					w.pop(0)
			if w and w[0] == "diff" and ext_diff(w[1:]):
				return []
			return [(git_lenses[w[0]], "GIT_PAGER", "cat")] if w and w[0] in git_lenses else []
		if prog == "jj":
			jj_valued = ("-R", "--repository", "--at-op", "--at-operation", "--config", "--config-file", "--color")
			while w and w[0].startswith("-"):
				if w[0] == "--":
					w.pop(0)
					break
				if w.pop(0) in jj_valued and w:
					w.pop(0)
			return [(jj_lenses[w[0]], "JJ_PAGER", "cat")] if w and w[0] in jj_lenses else []
		if prog == "gh":
			return [(gh_lenses.get(tuple(w[:2])), "GH_PAGER", "cat")]
		if prog == "docker":
			building = w[:1] == ["build"] or (w[:1] in (["compose"], ["buildx"]) and w[1:2] == ["build"])
			return [("docker.build", "BUILDKIT_PROGRESS", "plain")] if building else []
		return [simple[prog]] if prog in simple else []

	# Whether `git diff` with arguments `args` runs an external diff tool
	# (`GIT_EXTERNAL_DIFF` or `diff.external`, as difftastic is set up): no
	# lens reads what it prints, so git's pager stays.
	def ext_diff(args):
		if "--no-ext-diff" in args:
			return False
		if env.get("GIT_EXTERNAL_DIFF"):
			return True
		try:
			found = subprocess.run(
				["git", "config", "--get", "diff.external"],
				capture_output=True,
				text=True,
				cwd=str(env.get("PWD") or os.getcwd()),
			)
		except Exception:
			return False
		return bool(found.stdout.strip())

	# What the hints replaced, to put back once the command is done.
	hinted = []

	def unhint():
		while hinted:
			name, was_set, value = hinted.pop()
			if was_set:
				env[name] = value
			elif env.is_manually_set(name):
				del env[name]

	# The end of the prompt. prompt_toolkit draws only what changed, and
	# never a line's trailing blanks, so a mark in the prompt itself would
	# come when the first character is typed, if ever: it is written once the
	# prompt has been drawn for the first time instead, where the input
	# starts. readline prints the prompt whole, with the mark at its end
	# between \001 and \002 (zero width), in $PROMPT while the prompt is up.
	prompt_end = "\x1b]133;B\x07"
	drawn = []
	hooked = []
	shown = []

	def prompt_app():
		return getattr(getattr(XSH.shell, "prompter", None), "app", None)

	def rendered(app):
		if drawn:
			drawn.clear()
			app.output.write_raw(prompt_end)
			app.output.flush()

	@events.on_pre_prompt_format
	def _ksi_mark_prompt(**_):
		# Still up (Ctrl+C at the prompt skips on_post_prompt).
		if shown or not marks or prompt_app() is not None:
			return
		prompt = env.get("PROMPT", "")
		shown.append((env.is_manually_set("PROMPT"), prompt))
		if callable(prompt):
			env["PROMPT"] = lambda: str(prompt()) + "\001" + prompt_end + "\002"
		else:
			env["PROMPT"] = str(prompt) + "\001" + prompt_end + "\002"

	@events.on_post_prompt
	def _ksi_unmark_prompt(**_):
		drawn.clear()
		while shown:
			was_set, prompt = shown.pop()
			if was_set:
				env["PROMPT"] = prompt
			elif env.is_manually_set("PROMPT"):
				del env["PROMPT"]

	@events.on_pre_prompt
	def _ksi_prompt(**_):
		if resume_file[0]:
			path = resume_file[0]
			resume_file[0] = ""
			try:
				with open(path, "r", encoding="utf-8") as handle:
					argv = handle.read().splitlines()
			except OSError:
				argv = []
			try:
				os.unlink(path)
			except OSError:
				pass
			if argv:
				resolved = argv[0] if os.path.isabs(argv[0]) else shutil.which(argv[0])
				if resolved:
					line = " ".join(shlex.quote(arg) for arg in argv)
					if marks:
						emit("\x1b]133;C;cmdline_url=" + urllib.parse.quote(line, safe="") + "\x07")
					if cursor:
						emit("\x1b[2 q")
					try:
						code = subprocess.call(argv, executable=resolved)
					except OSError:
						code = 1
					if marks:
						emit(f"\x1b]133;D;{code}\x07")
		if cwd:
			report_cwd()
		if cursor:
			emit("\x1b[5 q")
		if not marks:
			return
		# The prompt starts where the cursor is: both shells draw it there.
		emit("\x1b]133;A\x07")
		app = prompt_app()
		if app is not None:
			if app not in hooked:
				app.after_render += rendered
				hooked.append(app)
			drawn[:] = [True]

	# The `?` lines run as calls (below), each source to its line; and the last
	# other command line, which a question may be about.
	asked = {}
	last = [""]

	@events.on_precommand
	def _ksi_precommand(cmd="", **_):
		_ksi_unmark_prompt()
		line = str(cmd).rstrip("\n")
		if line in asked:
			line = asked[line]
		else:
			last[0] = line
		if marks:
			emit(command_mark(line))
		for name, value in hints(line):
			hinted.append((name, env.is_manually_set(name), env.get(name)))
			env[name] = value
		if cursor:
			emit("\x1b[2 q")

	@events.on_postcommand
	def _ksi_postcommand(rtn=0, **_):
		unhint()
		if marks:
			emit("\x1b]133;D;%d\x07" % (rtn if isinstance(rtn, int) else 0))

	# `cd dir && program` reports `dir` before the program starts rather than
	# once it is done.
	@events.on_chdir
	def _ksi_chdir(**_):
		if cwd:
			report_cwd()

	ssh_script = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(rc_file))), "ssh", "ssh.sh")
	if "no-ssh" not in flags and os.sep == "/" and "ssh" not in XSH.aliases:
		XSH.aliases["ssh"] = ["sh", ssh_script]

	# With `TERN_ACP` set (Tern's executable), ACP agent CLIs open as ACP chats
	# through `tern acp`.
	tern = str(env.get("TERN_ACP", ""))
	if tern and shutil.which(tern):
		for cli in ("claude", "codex", "copilot", "agy", "vibe", "opencode", "pi"):
			if cli not in XSH.aliases:
				XSH.aliases[cli] = [tern, "acp", f"--typed={cli}"]

	# A line that starts with `?` asks omp instead of running (`tern ask`, see
	# app/tern/src/ask.rs): xonsh runs it as a call of `_tern_ask`, which the
	# marks report as the line typed, so the exchange is its output, and a
	# command the user takes from the answer is the next prompt's line
	# ($XONSH_PROMPT_NEXT_CMD with prompt_toolkit; readline types a queued line
	# that has no newline). Enter takes such a line whatever it ends with. omp
	# hears the last command and the status it left.
	ask_exe = str(env.get("TERN_EXE", ""))
	if ask_exe:
		import tempfile

		def question(text):
			text = text.strip("\n")
			return text.lstrip().startswith("?") and "\n" not in text

		def ask(line):
			fd, out = tempfile.mkstemp(prefix="tern-ask.")
			os.close(fd)
			status = env.get("LAST_RETURN_CODE", 0) or 0
			args = [ask_exe, "ask", "--shell", "xonsh", "--status", str(status), "--out", out]
			if last[0]:
				args += ["--last", last[0]]
			args += ["--", line.lstrip()[1:]]
			try:
				ret = subprocess.call(args)
			except OSError:
				ret = 127
			try:
				with open(out, encoding="utf-8") as handle:
					taken = handle.read()
			except OSError:
				taken = ""
			try:
				os.unlink(out)
			except OSError:
				pass
			if taken:
				shell = getattr(XSH.shell, "shell", None)
				if hasattr(shell, "cmdqueue"):
					shell.cmdqueue.append(taken.rstrip("\n"))
				else:
					env["XONSH_PROMPT_NEXT_CMD"] = taken
			if XSH.history is not None:
				XSH.history.last_cmd_rtn = ret

		XSH.ctx["_tern_ask"] = ask

		# Also asked whether Enter's line is complete: the answer is the same.
		@events.on_transform_command
		def _ksi_ask_transform(cmd, **_):
			line = str(cmd).rstrip("\n")
			if not question(line):
				return cmd
			src = "_tern_ask(%r)" % line
			asked[src] = line
			return src + "\n"

		@events.on_ptk_create
		def _ksi_ask_keys(bindings, **_):
			from prompt_toolkit.application.current import get_app
			from prompt_toolkit.filters import Condition
			from prompt_toolkit.keys import Keys

			typed = Condition(lambda: question(get_app().current_buffer.text))

			@bindings.add(Keys.ControlJ, filter=typed)
			@bindings.add(Keys.ControlM, filter=typed)
			def _ksi_ask_enter(event):
				event.current_buffer.validate_and_handle()

	# `tern`'s command line completes through the Tern that started this
	# shell: `$TERN_EXE __complete WORD…` (protocol:
	# app/tern/src/completion.rs). xonsh's completer API is recent; older
	# ones get none.
	tern_exe = str(env.get("TERN_EXE", ""))
	try:
		from xonsh.completers.commands import complete_command
		from xonsh.completers.completer import add_one_completer
		from xonsh.completers.path import complete_dir, contextual_complete_path
		from xonsh.completers.tools import RichCompletion, contextual_command_completer_for
		from xonsh.parsers.completion_context import CompletionContext
	except ImportError:
		tern_exe = ""

	def complete_tern(command):
		words = [arg.value for arg in command.args[1 : command.arg_index]]
		try:
			out = subprocess.run(
				[tern_exe, "__complete", *words, command.prefix],
				capture_output=True,
				text=True,
				timeout=10,
			).stdout
		except (OSError, subprocess.SubprocessError):
			return None
		found = set()
		paths = None
		for rec in out.splitlines():
			if rec in (":files", ":dirs"):
				paths = rec
			elif rec.startswith(":line "):
				# Word N of those given starts a command line of its own.
				at = int(rec[len(":line ") :]) + 1
				line = command._replace(args=command.args[at:], arg_index=command.arg_index - at)
				if line.arg_index == 0:
					return complete_command(line)
				return XSH.shell.shell.completer.complete_from_context(CompletionContext(line))
			else:
				parts = rec.split("\t")
				if len(parts) == 3 and parts[1].startswith(command.prefix):
					word = parts[1]
					if re.search(r"[\s'\"$@#;&|<>(){}\[\]`\\]", word):
						word = repr(word)
					found.add(RichCompletion(word, description=parts[2], append_space=True))
		if paths == ":files":
			found |= contextual_complete_path(command)[0]
		elif paths == ":dirs":
			found |= complete_dir(command)[0]
		return found or None

	if tern_exe:
		add_one_completer("tern", contextual_command_completer_for("tern")(complete_tern), "start")


_ksi_setup(__file__, globals())
del _ksi_setup
