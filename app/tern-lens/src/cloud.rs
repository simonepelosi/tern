//! Containers, Kubernetes, Helm, Terraform and cloud CLIs: status tables, build
//! steps, logs, `describe` sections, plan cards and JSON output.

use serde_json::{Value, json};
use stencil_term::{Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family, Incremental,
	build::{self, Align, Col, Diag, Item, MAX_ROWS, Node, NodeExt, Severity, Span, Truncate, span},
	collect, collect_done,
	command::Command,
	parse::{self, Columns},
	stream,
};

/// `docker` global options that take a value before the subcommand.
const DOCKER_VALUED: &[&str] = &[
	"-H",
	"--host",
	"-c",
	"--context",
	"--config",
	"-l",
	"--log-level",
	"--tlscacert",
	"--tlscert",
	"--tlskey",
];
/// `docker compose` options that take a value before the compose subcommand.
const COMPOSE_VALUED: &[&str] = &[
	"-f",
	"--file",
	"-p",
	"--project-name",
	"--profile",
	"--env-file",
	"--project-directory",
	"--ansi",
	"--progress",
	"--parallel",
];
/// `kubectl` options that take a value and may come before the verb.
const KUBE_VALUED: &[&str] = &[
	"-n",
	"--namespace",
	"--context",
	"--kubeconfig",
	"--cluster",
	"--user",
	"-s",
	"--server",
	"--request-timeout",
	"--token",
	"--as",
	"-o",
	"--output",
	"-l",
	"--selector",
	"--field-selector",
	"--sort-by",
	"-c",
	"--container",
];
/// `helm` options that take a value and may come before the command.
const HELM_VALUED: &[&str] = &[
	"-n",
	"--namespace",
	"--kube-context",
	"--kubeconfig",
	"-o",
	"--output",
	"--registry-config",
	"--repository-config",
];
/// `aws` global options that take a value.
const AWS_VALUED: &[&str] = &[
	"--profile",
	"--region",
	"--output",
	"--query",
	"--endpoint-url",
	"--color",
	"--ca-bundle",
	"--cli-read-timeout",
	"--cli-connect-timeout",
];
/// Static column ids for tables whose headers come from the output.
const IDS: [&str; 16] = [
	"c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10", "c11", "c12", "c13", "c14",
	"c15",
];
/// Span tones that tell compose services apart.
const SERVICE_TONES: [&str; 6] = ["accent", "info", "num", "path", "mark", "em"];

/// Containers, Kubernetes, Helm, Terraform and cloud CLIs.
pub const FAMILY: Family = Family {
	title_key: "families.containers_and_cloud",
	lenses: &[
		Builtin {
			id:           "docker.table",
			name_key:     "builtins.docker_table_name",
			commands_key: "builtins.docker_table_commands",
		},
		Builtin {
			id:           "docker.build",
			name_key:     "builtins.docker_build_name",
			commands_key: "builtins.docker_build_commands",
		},
		Builtin {
			id:           "docker.logs",
			name_key:     "builtins.docker_logs_name",
			commands_key: "builtins.docker_logs_commands",
		},
		Builtin {
			id:           "k8s.get",
			name_key:     "builtins.k8s_get_name",
			commands_key: "builtins.k8s_get_commands",
		},
		Builtin {
			id:           "k8s.describe",
			name_key:     "builtins.k8s_describe_name",
			commands_key: "builtins.k8s_describe_commands",
		},
		Builtin {
			id:           "k8s.helm",
			name_key:     "builtins.k8s_helm_name",
			commands_key: "builtins.k8s_helm_commands",
		},
		Builtin {
			id:           "tf.plan",
			name_key:     "builtins.tf_plan_name",
			commands_key: "builtins.tf_plan_commands",
		},
		Builtin {
			id:           "cloud.json",
			name_key:     "builtins.cloud_json_name",
			commands_key: "builtins.cloud_json_commands",
		},
	],
	open,
};

/// How a recognized cloud/container command builds its lens.
enum Dispatch {
	/// Live whole-output lens.
	Live(&'static str, View),
	/// Finish-only whole-output lens (e.g. JSON documents).
	Done(&'static str, View),
	/// Incremental streaming container/pod log lens.
	Logs,
}

/// A lens for the container, Kubernetes, Terraform and cloud CLI command lines
/// this family reads.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	if cmd
		.args
		.iter()
		.any(|a| matches!(a.as_str(), "--help" | "-h" | "-help" | "help"))
	{
		return None;
	}
	let dispatch = match cmd.program.as_str() {
		"docker" | "podman" | "nerdctl" => docker(cmd)?,
		"docker-compose" | "podman-compose" => compose(cmd)?,
		"kubectl" => kubectl(cmd)?,
		"helm" => helm(cmd)?,
		"terraform" | "tofu" => terraform(cmd)?,
		"aws" | "gcloud" | "az" => cloud(cmd)?,
		_ => return None,
	};
	let ctx = Ctx::of(cmd);
	Some(match dispatch {
		Dispatch::Live(id, view) => collect(id, view, ctx),
		Dispatch::Done(id, view) => collect_done(id, view, ctx),
		Dispatch::Logs => stream("docker.logs", LogsStream::new(is_compose(&ctx))),
	})
}

/// A view builder as `collect` takes it.
type View = fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>;

/// Recognizes `docker`/`podman`/`nerdctl` subcommands.
fn docker(cmd: &Command<'_>) -> Option<Dispatch> {
	let sub = cmd.sub(DOCKER_VALUED)?;
	let rest = cmd.rest(DOCKER_VALUED);
	let action = rest
		.iter()
		.find(|a| !a.starts_with('-'))
		.map(String::as_str);
	let pick = match (sub, action) {
		("compose", _) => return compose(&nested(cmd, rest)),
		("ps" | "images" | "stats", _)
		| ("container" | "image" | "volume" | "network" | "context", Some("ls" | "list" | "ps")) => {
			"docker.table"
		},
		("build" | "pull" | "push", _)
		| ("image" | "buildx" | "builder", Some("build" | "pull" | "push")) => "docker.build",
		("logs", _) | ("container", Some("logs")) => "docker.logs",
		_ => return None,
	};
	match pick {
		"docker.table" => {
			let quiet = cmd.flag(&["-q", "--quiet"]);
			let formatted = cmd
				.value(&["--format"])
				.is_some_and(|f| !f.starts_with("table"));
			let streaming = sub == "stats" && !cmd.flag(&["--no-stream"]);
			(!quiet && !formatted && !streaming).then_some(Dispatch::Live("docker.table", tables))
		},
		"docker.build" => {
			let progress = cmd
				.value(&["--progress"])
				.is_some_and(|p| p != "plain" && p != "auto");
			(!progress && !cmd.flag(&["-q", "--quiet"]))
				.then_some(Dispatch::Live("docker.build", build_view))
		},
		_ => Some(Dispatch::Logs),
	}
}

/// Recognizes compose subcommands (`docker compose …`, `docker-compose …`).
fn compose(cmd: &Command<'_>) -> Option<Dispatch> {
	match cmd.sub(COMPOSE_VALUED)? {
		"ps" => {
			let formatted = cmd
				.value(&["--format"])
				.is_some_and(|f| !f.starts_with("table"));
			(!formatted && !cmd.flag(&["-q", "--quiet"]))
				.then_some(Dispatch::Live("docker.table", tables))
		},
		"up" | "build" | "pull" | "push" => Some(Dispatch::Live("docker.build", build_view)),
		"logs" => Some(Dispatch::Logs),
		_ => None,
	}
}

/// The command `cmd` runs after its subcommand, as a command of its own
/// (`docker compose ps`).
fn nested<'a>(cmd: &Command<'a>, rest: &[String]) -> Command<'a> {
	let offset = cmd.args.len() - rest.len();
	Command {
		program: cmd.program.clone(),
		args:    rest.to_vec(),
		env:     Vec::new(),
		cwd:     cmd.cwd,
		line:    cmd.line,
		expands: cmd.expands,
		globs:   cmd
			.globs
			.iter()
			.filter_map(|i| i.checked_sub(offset))
			.collect(),
	}
}

/// Recognizes `kubectl get|top|describe|logs`.
fn kubectl(cmd: &Command<'_>) -> Option<Dispatch> {
	let output = cmd.value(&["-o", "--output"]);
	match cmd.sub(KUBE_VALUED)? {
		"get" => match output {
			None | Some("wide") => Some(Dispatch::Live("k8s.get", tables)),
			Some("json") => Some(Dispatch::Done("k8s.describe", k8s_json)),
			Some("yaml") => Some(Dispatch::Live("k8s.describe", yaml)),
			Some(_) => None,
		},
		"top" => Some(Dispatch::Live("k8s.get", top)),
		"describe" => Some(Dispatch::Live("k8s.describe", describe)),
		"logs" => Some(Dispatch::Logs),
		_ => None,
	}
}

/// Recognizes `helm list` and `helm status` in their table output.
fn helm(cmd: &Command<'_>) -> Option<Dispatch> {
	if cmd.value(&["-o", "--output"]).is_some_and(|o| o != "table") || cmd.flag(&["-q", "--short"]) {
		return None;
	}
	match cmd.sub(HELM_VALUED)? {
		"list" | "ls" => Some(Dispatch::Live("k8s.helm", tables)),
		"status" => Some(Dispatch::Live("k8s.helm", helm_status)),
		_ => None,
	}
}

/// Recognizes `terraform`/`tofu` `plan`, `apply` and `destroy` in their human
/// output.
fn terraform(cmd: &Command<'_>) -> Option<Dispatch> {
	if cmd.args.iter().any(|a| a == "-json" || a == "--json") {
		return None;
	}
	matches!(cmd.sub(&[])?, "plan" | "apply" | "destroy").then_some(Dispatch::Live("tf.plan", plan))
}

/// Recognizes `aws`, `gcloud` and `az` invocations whose output is JSON.
fn cloud(cmd: &Command<'_>) -> Option<Dispatch> {
	let json = match cmd.program.as_str() {
		"aws" => {
			let text = cmd.value(&["--output"]).is_some_and(|o| o != "json");
			!text && !matches!(cmd.sub(AWS_VALUED)?, "s3" | "configure" | "ssm" | "logs" | "deploy")
		},
		"gcloud" => cmd
			.value(&["--format"])
			.is_some_and(|f| f == "json" || f.starts_with("json(")),
		_ => {
			let text = cmd
				.value(&["-o", "--output"])
				.is_some_and(|o| o != "json" && o != "jsonc");
			!text
				&& !matches!(
					cmd.sub(&["-o", "--output", "--query", "--subscription"])?,
					"interactive" | "ssh" | "login"
				)
		},
	};
	json.then_some(Dispatch::Done("cloud.json", cloud_json))
}

/// The plain text of every line.
fn texts(lines: &[OutputLine]) -> Vec<&str> {
	lines.iter().map(|l| l.text.as_str()).collect()
}

/// Every line joined, for whole-document parsers.
fn joined(lines: &[OutputLine]) -> String {
	texts(lines).join("\n")
}

/// `node` followed by an overflow line when `total` exceeds what it shows.
fn with_overflow(node: Node, total: usize) -> Node {
	if total > MAX_ROWS {
		build::col(vec![node, build::overflow(total - MAX_ROWS)])
	} else {
		node
	}
}

/// A collapsed section holding the raw JSON tree, beside a table read from it.
fn tree_toggle(tree: Node) -> Node {
	build::section(vec![span(stencil_i18n::tr!("cloud.json"), "muted")], vec![tree]).collapsed(true)
}

/// A number with an optional unit suffix (`250m`, `2011Mi`, `12.58MB`,
/// `18.20kB`, `2.8GB`), for ratios between values.
fn amount(s: &str) -> Option<f64> {
	let s = s.trim();
	let end = s
		.find(|c: char| !(c.is_ascii_digit() || c == '.'))
		.unwrap_or(s.len());
	let n: f64 = s[..end].parse().ok()?;
	let scale = match &s[end..] {
		"" | "B" => 1.0,
		"m" => 1e-3,
		"k" | "K" | "kB" | "KB" => 1e3,
		"Ki" | "KiB" => 1024.0,
		"M" | "MB" => 1e6,
		"Mi" | "MiB" => 1024f64.powi(2),
		"G" | "GB" => 1e9,
		"Gi" | "GiB" => 1024f64.powi(3),
		"T" | "TB" => 1e12,
		"Ti" | "TiB" => 1024f64.powi(4),
		_ => return None,
	};
	Some(n * scale)
}

/// An eight-cell block bar filled to `frac`; any positive fraction shows at
/// least a sliver.
fn bar(frac: f64) -> String {
	const PARTS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
	let eighths = (frac.clamp(0.0, 1.0) * 64.0).round() as usize;
	let eighths = if frac > 0.0 { eighths.max(1) } else { eighths };
	let used = eighths / 8 + usize::from(eighths % 8 > 0);
	let mut s = "█".repeat(eighths / 8);
	s.push_str(PARTS[eighths % 8]);
	s.push_str(&" ".repeat(8 - used));
	s
}

/// Tone of a fraction against the usual 70 % / 90 % thresholds.
fn load_tone(frac: f64) -> &'static str {
	if frac >= 0.9 {
		"error"
	} else if frac >= 0.7 {
		"warning"
	} else {
		"success"
	}
}

/// `tone` plus `extra` as one span style.
fn style(tone: &str, extra: &str) -> String {
	[tone, extra]
		.iter()
		.filter(|s| !s.is_empty())
		.copied()
		.collect::<Vec<_>>()
		.join(" ")
}

/// Space-separated `code` chips.
fn chips<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<Span> {
	let mut spans = Vec::new();
	for item in items.into_iter().map(str::trim).filter(|s| !s.is_empty()) {
		if !spans.is_empty() {
			spans.push(span(" ", ""));
		}
		spans.push(span(item, "code"));
	}
	spans
}

/// Tone of a container, pod, release or condition status by its first word.
fn status_tone(s: &str) -> &'static str {
	let word = s
		.split(|c: char| c.is_whitespace() || c == ':')
		.next()
		.unwrap_or("")
		.to_ascii_lowercase();
	match word.as_str() {
		"up" | "running" | "active" | "bound" | "ready" | "deployed" | "healthy" | "succeeded"
		| "available" | "true" => "success",
		"exited" => {
			let code = s
				.split_once('(')
				.and_then(|(_, r)| r.split_once(')'))
				.and_then(|(c, _)| c.trim().parse::<i32>().ok());
			if code == Some(0) { "muted" } else { "error" }
		},
		"completed" | "created" | "superseded" | "uninstalled" | "released" | "removed"
		| "terminated" => "muted",
		"restarting" | "paused" | "pending" | "terminating" | "containercreating"
		| "podinitializing" | "init" | "unknown" | "false" | "starting" | "waiting" | "removing" => {
			"warning"
		},
		"crashloopbackoff"
		| "error"
		| "imagepullbackoff"
		| "errimagepull"
		| "oomkilled"
		| "failed"
		| "evicted"
		| "dead"
		| "notready"
		| "createcontainerconfigerror"
		| "createcontainererror"
		| "invalidimagename"
		| "unhealthy" => "error",
		w if w.starts_with("pending-") || w.starts_with("uninstalling") => "warning",
		_ => "",
	}
}

/// A status cell: the state toned, a trailing docker health check toned on its
/// own.
fn status_spans(cell: &str) -> Vec<Span> {
	let health = cell
		.rfind(" (")
		.filter(|&i| cell.ends_with(')') && cell[i..].contains("health"));
	let (main, health) = match health {
		Some(i) => (&cell[..i], Some(&cell[i + 1..])),
		None => (cell, None),
	};
	let mut spans = vec![span(main, &style(status_tone(main), "strong"))];
	if let Some(h) = health {
		let tone = if h.contains("unhealthy") {
			"error"
		} else if h.contains("starting") {
			"warning"
		} else {
			"success"
		};
		spans.push(span(" ", ""));
		spans.push(span(h, tone));
	}
	spans
}

/// How a table column's cells are read, by its header.
#[derive(Clone, Copy, PartialEq)]
enum Cell {
	Plain,
	Name,
	Id,
	Status,
	Ports,
	Size,
	Ready,
	Restarts,
	Muted,
	Percent,
	Num,
	EventType,
	Message,
	Wide,
}

impl Cell {
	/// The reading of a column headed `head` (docker, kubectl, helm and
	/// `describe` headers).
	fn of(head: &str) -> Self {
		match head.to_ascii_uppercase().as_str() {
			"NAME" | "NAMES" => Self::Name,
			"CONTAINER ID" | "IMAGE ID" | "NETWORK ID" | "ID" => Self::Id,
			"STATUS" | "STATE" => Self::Status,
			"PORTS" | "PORT(S)" => Self::Ports,
			"SIZE" | "DISK USAGE" | "CONTENT SIZE" => Self::Size,
			"READY" => Self::Ready,
			"RESTARTS" => Self::Restarts,
			"AGE" | "CREATED" | "UPDATED" | "NAMESPACE" | "FROM" | "LAST SEEN" | "DRIVER"
			| "SCOPE" => Self::Muted,
			"CPU %" | "MEM %" | "CPU(%)" | "MEMORY(%)" => Self::Percent,
			"REVISION" | "PIDS" | "UP-TO-DATE" | "AVAILABLE" | "DESIRED" | "CURRENT" => Self::Num,
			"TYPE" => Self::EventType,
			"MESSAGE" => Self::Message,
			"COMMAND" | "CHART" | "IMAGE" => Self::Wide,
			_ => Self::Plain,
		}
	}

	/// The table column for this reading.
	fn column(self, id: &'static str, head: &str) -> Col {
		let (priority, grow, align, truncate) = match self {
			Self::Name => (10, 1.0, Align::Start, Truncate::End),
			Self::Status => (8, 0.0, Align::Start, Truncate::End),
			Self::Message => (7, 1.0, Align::Start, Truncate::End),
			Self::Ready => (6, 0.0, Align::Start, Truncate::End),
			Self::Restarts | Self::EventType => (5, 0.0, Align::Start, Truncate::End),
			Self::Percent => (4, 0.0, Align::Start, Truncate::End),
			Self::Size => (3, 0.0, Align::Start, Truncate::End),
			Self::Ports => (2, 0.5, Align::Start, Truncate::End),
			Self::Plain => (1, 0.0, Align::Start, Truncate::End),
			Self::Num => (1, 0.0, Align::End, Truncate::End),
			Self::Muted => (0, 0.0, Align::Start, Truncate::End),
			Self::Wide => (-1, 0.5, Align::Start, Truncate::Middle),
			Self::Id => (-2, 0.0, Align::Start, Truncate::End),
		};
		Col { align, priority, grow, truncate, ..Col::new(id, head) }
	}

	/// Spans of `cell`; `max` is the column's largest amount, `warn` whether the
	/// row is a warning event.
	fn spans(self, cell: &str, max: f64, warn: bool) -> Vec<Span> {
		if cell.is_empty() {
			return Vec::new();
		}
		if cell == "<none>" || cell == "<unknown>" {
			return vec![span(cell, "muted")];
		}
		match self {
			Self::Name => vec![span(cell, "strong")],
			Self::Id => vec![span(cell, "muted")],
			Self::Status => status_spans(cell),
			Self::Ports => chips(cell.split(',')),
			Self::Size => match amount(cell) {
				Some(v) if max > 0.0 => {
					vec![span(bar(v / max), "accent"), span(" ", ""), span(cell, "num")]
				},
				_ => vec![span(cell, "num")],
			},
			Self::Ready => {
				let full = cell
					.split_once('/')
					.and_then(|(a, b)| Some(a.parse::<u32>().ok()? >= b.parse::<u32>().ok()?));
				vec![span(cell, full.map_or_default(|f| if f { "success" } else { "warning" }))]
			},
			Self::Restarts => {
				let n = cell
					.split_whitespace()
					.next()
					.and_then(|n| n.parse::<u32>().ok())
					.unwrap_or(0);
				vec![span(cell, if n > 0 { "warning" } else { "muted" })]
			},
			Self::Muted => vec![span(cell, "muted")],
			Self::Percent => match cell.trim_end_matches('%').parse::<f64>() {
				Ok(p) => {
					vec![span(bar(p / 100.0), load_tone(p / 100.0)), span(" ", ""), span(cell, "num")]
				},
				Err(_) => vec![span(cell, "num")],
			},
			Self::Num => vec![span(cell, "num")],
			Self::EventType => vec![span(
				cell,
				if cell == "Warning" {
					"warning strong"
				} else {
					"muted"
				},
			)],
			Self::Message => vec![span(cell, if warn { "warning" } else { "" })],
			Self::Wide | Self::Plain => vec![span(cell, "")],
		}
	}
}

/// A table of `c` with cells toned by their headers, or `None` without rows.
fn table_node(c: &Columns) -> Option<Node> {
	if c.head.len() > IDS.len() || c.rows.is_empty() {
		return None;
	}
	let kinds: Vec<Cell> = c.head.iter().map(|h| Cell::of(h)).collect();
	let max: Vec<f64> = (0..c.head.len())
		.map(|j| {
			c.rows
				.iter()
				.filter_map(|r| amount(r.get(j)?))
				.fold(0.0, f64::max)
		})
		.collect();
	let event_type = kinds.iter().position(|k| *k == Cell::EventType);
	let cols = c
		.head
		.iter()
		.zip(&kinds)
		.enumerate()
		.map(|(j, (h, k))| k.column(IDS[j], h))
		.collect();
	let rows: Vec<Vec<Vec<Span>>> = c
		.rows
		.iter()
		.take(MAX_ROWS)
		.map(|r| {
			let warn = event_type
				.and_then(|i| r.get(i))
				.is_some_and(|t| t == "Warning");
			(0..c.head.len())
				.map(|j| kinds[j].spans(r.get(j).map_or_default(String::as_str), max[j], warn))
				.collect()
		})
		.collect();
	Some(with_overflow(build::table(cols, rows), c.rows.len()))
}

/// Status tables (`docker ps`, `kubectl get`, `helm list`, …); blank-line
/// separated tables become one section each.
fn tables(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let mut parts: Vec<(String, usize, Node)> = texts
		.split(|t| t.trim().is_empty())
		.filter_map(|g| {
			let c = parse::columns(g)?;
			let node = table_node(&c)?;
			Some((
				resource_kind(&c).unwrap_or_else(|| stencil_i18n::tr!("cloud.resources").into_owned()),
				c.rows.len(),
				node,
			))
		})
		.collect();
	match parts.len() {
		0 => None,
		1 => parts.pop().map(|(_, _, node)| node),
		_ => Some(build::col(
			parts
				.into_iter()
				.map(|(kind, n, node)| {
					build::section(vec![span(kind, "strong"), span(format!(" {n}"), "muted")], vec![
						node,
					])
				})
				.collect(),
		)),
	}
}

/// The resource kind of a `kubectl get a,b` table from its `kind/name` names.
fn resource_kind(c: &Columns) -> Option<String> {
	let j = c.head.iter().position(|h| h == "NAME")?;
	c.rows
		.first()?
		.get(j)?
		.split_once('/')
		.map(|(kind, _)| kind.to_string())
}

/// `kubectl top`: one row per node or pod with CPU and memory meters.
fn top(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let body: Vec<&str> = texts(lines)
		.into_iter()
		.filter(|t| !t.trim().is_empty())
		.collect();
	let c = parse::columns(&body)?;
	let at = |name: &str| c.head.iter().position(|h| h == name);
	let name = at("NAME").or_else(|| at("POD")).unwrap_or(0);
	let namespace = at("NAMESPACE");
	let metrics: Vec<(&str, Option<usize>, Option<usize>, f64)> =
		[("CPU", "CPU(%)"), ("MEMORY", "MEMORY(%)")]
			.into_iter()
			.map(|(m, pct)| {
				let abs = c
					.head
					.iter()
					.position(|h| h.starts_with(m) && !h.ends_with("(%)"));
				let max = abs.map_or_default(|j| {
					c.rows
						.iter()
						.filter_map(|r| amount(r.get(j)?))
						.fold(0.0, f64::max)
				});
				(m, abs, at(pct), max)
			})
			.filter(|(_, abs, pct, _)| abs.is_some() || pct.is_some())
			.collect();
	if metrics.is_empty() || c.rows.is_empty() {
		return None;
	}
	let rows = c
		.rows
		.iter()
		.take(MAX_ROWS)
		.map(|r| {
			let title = cell(r, Some(name)).unwrap_or("");
			let mut head = Vec::new();
			if let Some(ns) = cell(r, namespace) {
				head.push(span(format!("{ns} "), "muted"));
			}
			head.push(span(title, "strong"));
			let mut kids = vec![build::text(head)];
			for &(metric, abs, pct, max) in &metrics {
				let abs = cell(r, abs);
				let pct = cell(r, pct);
				let pct_value = pct
					.and_then(|p| p.trim_end_matches('%').parse::<f64>().ok())
					.map(|p| p / 100.0);
				let value = pct_value
					.or_else(|| Some(amount(abs?)? / max).filter(|v| v.is_finite()))
					.unwrap_or(0.0);
				let mut label = vec![span(if metric == "CPU" { "CPU" } else { "MEM" }, "muted")];
				if let Some(a) = abs {
					label.extend([span(" ", ""), span(a, "num")]);
				}
				if let Some(p) = pct {
					label.extend([span(" · ", "muted"), span(p, "num")]);
				}
				let meter = build::meter(value, label);
				kids.push(if pct_value.is_some() {
					meter.prop("thresholds", json!({"warn": 0.7, "bad": 0.9}))
				} else {
					meter
				});
			}
			build::row(kids).key(title)
		})
		.collect();
	Some(with_overflow(build::col(rows), c.rows.len()))
}

/// Cell `j` of row `r`, when both exist.
fn cell(r: &[String], j: Option<usize>) -> Option<&str> {
	j.and_then(|j| r.get(j)).map(String::as_str)
}

/// Leading spaces of `line`.
fn indent(line: &str) -> usize {
	line.len() - line.trim_start_matches(' ').len()
}

/// A `Key:  value` field of `describe` output (key text before the first colon
/// that ends a word).
fn field(s: &str) -> Option<(&str, &str)> {
	let at = s
		.char_indices()
		.find(|&(i, c)| c == ':' && s[i + 1..].chars().next().is_none_or(char::is_whitespace))?
		.0;
	let key = &s[..at];
	let plausible = !key.is_empty()
		&& key.len() <= 48
		&& !key.contains("  ")
		&& !key.starts_with(['/', '-', '[', '"']);
	plausible.then(|| (key, s[at + 1..].trim()))
}

/// Spans of a `describe` value: statuses toned, `<none>` muted.
fn value_spans(key: &str, value: &str) -> Vec<Span> {
	if value == "<none>" || value == "<unset>" {
		return vec![span(value, "muted")];
	}
	match key {
		"Status" | "State" | "Ready" | "Phase" | "Last State" => status_spans(value),
		_ => vec![span(value, "")],
	}
}

/// `kubectl describe`: a card per object with kv fields, sections for nested
/// blocks, and tables for conditions and events.
fn describe(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let starts: Vec<usize> = texts
		.iter()
		.enumerate()
		.filter(|(_, t)| t.starts_with("Name:"))
		.map(|(i, _)| i)
		.collect();
	let mut cards = Vec::new();
	for (n, &start) in starts.iter().enumerate() {
		let end = starts.get(n + 1).copied().unwrap_or(texts.len());
		let object = &texts[start..end];
		let name = field(object[0]).map_or_default(|(_, v)| v);
		let namespace = object
			.iter()
			.find_map(|l| field(l).filter(|(k, _)| *k == "Namespace" && indent(l) == 0))
			.map(|(_, v)| v);
		let mut head = vec![span(name, "strong")];
		if let Some(ns) = namespace {
			head.push(span(format!("  {ns}"), "muted"));
		}
		cards
			.push(build::card(head, block(object)).key(format!("{}/{name}", namespace.unwrap_or(""))));
	}
	match cards.len() {
		0 => None,
		1 => cards.pop(),
		_ => Some(build::col(cards)),
	}
}

/// Kv items, sections and tables of `describe` lines that share the indent of
/// the first.
fn block(lines: &[&str]) -> Vec<Node> {
	let mut out = Vec::new();
	let mut items: Vec<(Vec<Span>, Vec<Span>)> = Vec::new();
	let flush = |items: &mut Vec<(Vec<Span>, Vec<Span>)>, out: &mut Vec<Node>| {
		if !items.is_empty() {
			out.push(build::kv(std::mem::take(items)));
		}
	};
	let mut i = 0;
	while i < lines.len() {
		let line = lines[i];
		i += 1;
		if line.trim().is_empty() {
			continue;
		}
		let own = indent(line);
		let start = i;
		while i < lines.len() && (lines[i].trim().is_empty() || indent(lines[i]) > own) {
			i += 1;
		}
		let children: Vec<&str> = lines[start..i]
			.iter()
			.copied()
			.filter(|l| !l.trim().is_empty())
			.collect();
		let body = line.trim_start();
		let Some((key, value)) = field(body) else {
			flush(&mut items, &mut out);
			out.push(build::text(vec![span(body.trim_end(), "mono")]));
			out.extend(
				children
					.iter()
					.map(|c| build::text(vec![span(c.trim(), "mono")])),
			);
			continue;
		};
		if value.is_empty() {
			if children.is_empty() {
				items.push((vec![span(key, "")], Vec::new()));
				continue;
			}
			flush(&mut items, &mut out);
			let content = if key == "Events"
				|| key == "Conditions"
				|| children
					.get(1)
					.is_some_and(|l| l.trim().starts_with("----"))
			{
				let rows: Vec<&str> = children
					.iter()
					.map(|l| l.trim_end())
					.filter(|l| !l.trim_start().starts_with("----"))
					.collect();
				let base = rows.iter().map(|l| indent(l)).min().unwrap_or(0);
				let rows: Vec<&str> = rows.iter().map(|l| &l[base..]).collect();
				match parse::columns(&rows).as_ref().and_then(table_node) {
					Some(table) => vec![table],
					None => block(&children),
				}
			} else {
				block(&children)
			};
			out.push(build::section(vec![span(key, "strong")], content).key(key));
			continue;
		}
		let value_col = line.len() - line[line.find(':').unwrap_or(0) + 1..].trim_start().len();
		if !children.is_empty() && children.iter().all(|c| indent(c) >= value_col) {
			let values = std::iter::once(value).chain(children.iter().map(|c| c.trim()));
			items.push((vec![span(key, "")], chips(values)));
			continue;
		}
		items.push((vec![span(key, "")], value_spans(key, value)));
		for child in &children {
			let text = child.trim();
			match field(text) {
				Some((k, v)) => items.push((vec![span(format!("  {k}"), "muted")], value_spans(k, v))),
				None => items.push((Vec::new(), vec![span(text, "mono")])),
			}
		}
	}
	flush(&mut items, &mut out);
	out
}

/// `kubectl get -o json`: the JSON tree; a `List` also as a
/// name/kind/namespace/status table.
fn k8s_json(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let doc: Value = serde_json::from_str(&joined(lines)).ok()?;
	let tree = parse::json_tree_from_docs(std::slice::from_ref(&doc))?;
	let Some(items) = doc.get("items").and_then(Value::as_array) else {
		return Some(tree);
	};
	let cols = vec![
		Col { priority: 10, grow: 1.0, ..Col::new("name", stencil_i18n::tr!("cloud.name")) },
		Col::new("kind", stencil_i18n::tr!("cloud.kind")),
		Col::new("namespace", stencil_i18n::tr!("cloud.namespace")),
		Col { priority: 8, ..Col::new("status", stencil_i18n::tr!("cloud.status")) },
	];
	let rows: Vec<Vec<Vec<Span>>> = items
		.iter()
		.take(MAX_ROWS)
		.map(|item| {
			let meta = |k: &str| {
				item
					.pointer(&format!("/metadata/{k}"))
					.and_then(Value::as_str)
					.unwrap_or("")
			};
			let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
			let status = item
				.pointer("/status/phase")
				.and_then(Value::as_str)
				.unwrap_or("");
			vec![
				vec![span(meta("name"), "strong")],
				vec![span(kind, "")],
				vec![span(meta("namespace"), "muted")],
				status_spans(status),
			]
		})
		.collect();
	Some(build::col(vec![with_overflow(build::table(cols, rows), items.len()), tree_toggle(tree)]))
}

/// `-o yaml`: the document as highlighted YAML.
fn yaml(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let text = joined(lines);
	(!text.trim().is_empty()).then(|| build::code(text.trim_end(), Some("yaml"), None))
}

/// `helm status`: release fields as kv, `NOTES:` as markdown.
fn helm_status(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let notes_at = texts.iter().position(|t| *t == "NOTES:");
	let head = &texts[..notes_at.unwrap_or(texts.len())];
	let items: Vec<(Vec<Span>, Vec<Span>)> = head
		.iter()
		.filter_map(|t| field(t))
		.map(|(k, v)| {
			let key = build::sentence_case(k);
			let value = if k == "STATUS" {
				status_spans(v)
			} else {
				vec![span(v, "")]
			};
			(vec![span(key, "")], value)
		})
		.collect();
	if items.is_empty() {
		return None;
	}
	let mut out = vec![build::kv(items)];
	if let Some(at) = notes_at {
		let notes = texts[at + 1..].join("\n");
		if !notes.trim().is_empty() {
			out.push(build::section(vec![span(stencil_i18n::tr!("cloud.notes"), "strong")], vec![
				build::md(notes.trim_end()),
			]));
		}
	}
	Some(build::col(out))
}

/// Severity of a log line.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Level {
	Error,
	Warn,
	Info,
	Debug,
}

impl Level {
	/// The level a word names (`ERROR`, `warn`, `LOG`, `panic`, …).
	fn of(word: &str) -> Option<Self> {
		match word
			.trim_matches(|c: char| !c.is_ascii_alphabetic())
			.to_ascii_lowercase()
			.as_str()
		{
			"error" | "err" | "eror" | "fatal" | "crit" | "critical" | "panic" | "emerg" | "alert"
			| "severe" => Some(Self::Error),
			"warn" | "warning" | "wrn" => Some(Self::Warn),
			"info" | "inf" | "log" | "notice" | "information" => Some(Self::Info),
			"debug" | "dbg" | "trace" | "trc" | "verbose" => Some(Self::Debug),
			_ => None,
		}
	}

	/// Badge text and span tone.
	fn badge(self) -> (std::borrow::Cow<'static, str>, &'static str) {
		match self {
			Self::Error => (stencil_i18n::tr!("levels.error"), "error"),
			Self::Warn => (stencil_i18n::tr!("levels.warn"), "warning"),
			Self::Info => (stencil_i18n::tr!("levels.info"), "info"),
			Self::Debug => (stencil_i18n::tr!("levels.debug"), "muted"),
		}
	}
}

/// One log line read into its parts.
#[derive(Debug, PartialEq)]
struct Entry {
	service: Option<String>,
	time:    Option<String>,
	level:   Option<Level>,
	message: String,
}

/// Byte length of a leading ISO date-time (`2026-09-30T00:12:02.001Z`,
/// `[2026-09-30 00:12:02]`, `… UTC`).
fn timestamp(s: &str) -> Option<usize> {
	let b = s.as_bytes();
	let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
	let open = b.first() == Some(&b'[');
	let mut i = usize::from(open);
	let date = (0..4).all(|k| digit(i + k))
		&& b.get(i + 4) == Some(&b'-')
		&& digit(i + 5)
		&& digit(i + 6)
		&& b.get(i + 7) == Some(&b'-');
	if !(date && digit(i + 8) && digit(i + 9)) {
		return None;
	}
	i += 10;
	if matches!(b.get(i), Some(b'T' | b' '))
		&& digit(i + 1)
		&& digit(i + 2)
		&& b.get(i + 3) == Some(&b':')
	{
		i += 1;
		while b
			.get(i)
			.is_some_and(|c| c.is_ascii_digit() || matches!(c, b':' | b'.' | b','))
		{
			i += 1;
		}
		if b.get(i) == Some(&b'Z') {
			i += 1;
		} else if matches!(b.get(i), Some(b'+' | b'-')) && digit(i + 1) && digit(i + 2) {
			i += 3;
			while b.get(i).is_some_and(|c| c.is_ascii_digit() || *c == b':') {
				i += 1;
			}
		}
		if s[i..].starts_with(" UTC") {
			i += 4;
		}
	}
	if open {
		if b.get(i) != Some(&b']') {
			return None;
		}
		i += 1;
	}
	Some(i)
}

/// A structured JSON log line (`{"time", "level", "msg"}`).
fn json_entry(s: &str) -> Option<Entry> {
	if !s.starts_with('{') {
		return None;
	}
	let doc: Value = serde_json::from_str(s).ok()?;
	let pick = |keys: &[&str]| {
		keys
			.iter()
			.find_map(|k| doc.get(*k))
			.map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
	};
	let message = pick(&["msg", "message"])?;
	Some(Entry {
		service: None,
		time: pick(&["time", "ts", "timestamp", "@timestamp"]),
		level: pick(&["level", "lvl", "severity"]).and_then(|l| Level::of(&l)),
		message,
	})
}

/// A klog line (`I0930 00:10:03.000123       1 main.go:42] message`).
fn klog_entry(s: &str) -> Option<Entry> {
	let b = s.as_bytes();
	let level = match b.first()? {
		b'I' => Level::Info,
		b'W' => Level::Warn,
		b'E' | b'F' => Level::Error,
		_ => return None,
	};
	if !(b.len() > 6 && b[1..5].iter().all(u8::is_ascii_digit) && b[5] == b' ') {
		return None;
	}
	let (head, message) = s.split_once("] ")?;
	let time = head[1..]
		.split_whitespace()
		.take(2)
		.collect::<Vec<_>>()
		.join(" ");
	Some(Entry {
		service: None,
		time:    Some(time),
		level:   Some(level),
		message: message.to_string(),
	})
}

/// A compose `service  | line` prefix and the rest of the line.
fn service_prefix(line: &str) -> Option<(&str, &str)> {
	let bar = line.find('|')?;
	let service = line[..bar].trim_end();
	let padded = line[..bar].ends_with(' ');
	let plausible = padded && !service.is_empty() && !service.contains(char::is_whitespace);
	plausible.then(|| {
		(
			service,
			line[bar + 1..]
				.strip_prefix(' ')
				.unwrap_or_else(|| &line[bar + 1..]),
		)
	})
}

/// A log line read into service, time, level and message.
fn entry(line: &str, compose: bool) -> Entry {
	let (service, rest) = match compose.then(|| service_prefix(line)).flatten() {
		Some((s, r)) => (Some(s.to_string()), r),
		None => (None, line),
	};
	if let Some(e) = json_entry(rest).or_else(|| klog_entry(rest)) {
		return Entry { service, ..e };
	}
	let (time, rest) = match timestamp(rest) {
		Some(n) => (Some(rest[..n].trim_matches(['[', ']']).to_string()), rest[n..].trim_start()),
		None => (None, rest.trim_start()),
	};
	let first = rest.split_whitespace().next().unwrap_or("");
	let (level, message) = match Level::of(first) {
		Some(level) if first.len() <= 10 => (Some(level), rest[first.len()..].trim_start()),
		_ => {
			let keyed = rest
				.split_whitespace()
				.find_map(|w| w.strip_prefix("level=").or_else(|| w.strip_prefix("lvl=")));
			let shouted = || {
				let upper = |w: &&str| {
					w.bytes().any(|c| c.is_ascii_alphabetic())
						&& !w.bytes().any(|c| c.is_ascii_lowercase())
				};
				rest
					.split_whitespace()
					.take(3)
					.filter(upper)
					.find_map(Level::of)
			};
			(
				keyed
					.and_then(|l| Level::of(l.trim_matches('"')))
					.or_else(shouted),
				rest,
			)
		},
	};
	Entry { service, time, level, message: message.to_string() }
}

/// A log table: muted time, service colored per service, level badge, message.
fn log_table(entries: &[Entry]) -> Option<Node> {
	log_table_with(entries, &[])
}

/// Renders committed `entries` followed by uncommitted `extra` entries as a log
/// table.
fn log_table_with(entries: &[Entry], extra: &[Entry]) -> Option<Node> {
	let total = entries.len() + extra.len();
	if total == 0 {
		return None;
	}
	let all = || entries.iter().chain(extra);
	let has_time = all().any(|e| e.time.is_some());
	let has_service = all().any(|e| e.service.is_some());
	let mut services: Vec<&str> = Vec::new();
	for s in all().filter_map(|e| e.service.as_deref()) {
		if !services.contains(&s) {
			services.push(s);
		}
	}
	let mut cols = Vec::new();
	if has_time {
		cols.push(Col::new("time", stencil_i18n::tr!("cloud.time")));
	}
	if has_service {
		cols.push(Col { priority: 6, ..Col::new("service", stencil_i18n::tr!("cloud.service")) });
	}
	cols.push(Col { priority: 8, ..Col::new("level", stencil_i18n::tr!("cloud.level")) });
	cols.push(Col {
		priority: 10,
		grow: 1.0,
		..Col::new("message", stencil_i18n::tr!("cloud.message"))
	});
	let skip = total.saturating_sub(MAX_ROWS);
	let rows: Vec<Vec<Vec<Span>>> = all()
		.skip(skip)
		.map(|e| {
			let mut cells: Vec<Vec<Span>> = Vec::new();
			if has_time {
				cells.push(e.time.iter().map(|t| span(t.as_str(), "muted")).collect());
			}
			if has_service {
				cells.push(
					e.service
						.iter()
						.map(|s| {
							let n = services.iter().position(|x| x == s).unwrap_or(0);
							span(s.as_str(), &style(SERVICE_TONES[n % SERVICE_TONES.len()], "strong"))
						})
						.collect(),
				);
			}
			cells.push(
				e.level
					.map(Level::badge)
					.map_or_default(|(t, tone)| vec![span(t, &style(tone, "strong"))]),
			);
			cells.push(vec![span(e.message.as_str(), "")]);
			cells
		})
		.collect();
	let table = build::table(cols, rows);
	Some(if skip > 0 {
		build::col(vec![build::overflow(skip), table])
	} else {
		table
	})
}

/// Whether the command is a compose command, whose log lines carry `service |`
/// prefixes.
fn is_compose(ctx: &Ctx) -> bool {
	ctx.program.ends_with("compose") || ctx.args.iter().any(|a| a == "compose")
}

/// Incremental state for `docker logs`, `compose logs`, and `kubectl logs`.
struct LogsStream {
	compose: bool,
	entries: Vec<Entry>,
}

impl LogsStream {
	const fn new(compose: bool) -> Self {
		Self { compose, entries: Vec::new() }
	}
}

impl Incremental for LogsStream {
	fn push(&mut self, line: &OutputLine) {
		if !line.text.trim().is_empty() {
			self.entries.push(entry(&line.text, self.compose));
		}
	}

	fn view(&mut self, tail: &[OutputLine], _status: Option<i32>) -> Option<Node> {
		let extra: Vec<Entry> = tail
			.iter()
			.filter(|l| !l.text.trim().is_empty())
			.map(|l| entry(&l.text, self.compose))
			.collect();
		log_table_with(&self.entries, &extra)
	}
}

/// Where a build step stands.
#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
	Running,
	Done,
	Cached,
	Canceled,
	Failed,
}

/// A build step, image layer or compose resource.
#[derive(Debug)]
struct Step {
	id:       String,
	label:    String,
	state:    State,
	took:     Option<String>,
	detail:   Option<String>,
	progress: Option<f64>,
	stage:    bool,
}

impl Step {
	/// A running step.
	fn new(id: impl Into<String>, label: impl Into<String>, stage: bool) -> Self {
		Self {
			id: id.into(),
			label: label.into(),
			state: State::Running,
			took: None,
			detail: None,
			progress: None,
			stage,
		}
	}

	/// Tone and state word, given the exit status once finished.
	const fn tone(&self, status: Option<i32>) -> (&'static str, Option<&'static str>) {
		match self.state {
			State::Done => ("success", None),
			State::Cached => ("muted", Some("cloud.cached_step")),
			State::Canceled => ("muted", Some("cloud.canceled_step")),
			State::Failed => ("error", Some("cloud.error_step")),
			State::Running if status.is_some() => ("muted", Some("cloud.unfinished_step")),
			State::Running => ("pending", None),
		}
	}

	/// The step as a list item.
	fn item(&self, status: Option<i32>) -> Item {
		let (tone, word) = self.tone(status);
		let internal = !self.stage && self.label.starts_with('[');
		let mut detail = Vec::new();
		if let Some(w) = word {
			detail.push(span(stencil_i18n::tr!(w), &style(tone, "strong")));
		}
		if let Some(d) = &self.detail {
			if !detail.is_empty() {
				detail.push(span(" ", ""));
			}
			detail.push(span(d.as_str(), "muted"));
		}
		Item {
			label: vec![span(self.label.as_str(), if internal { "muted" } else { "" })],
			detail,
			value: self
				.took
				.iter()
				.map(|t| span(t.as_str(), "muted num"))
				.collect(),
			tone: Some(tone),
			..Item::default()
		}
	}
}

/// `A / B` or `A/B` byte progress anywhere in `s`, as a fraction.
fn byte_progress(s: &str) -> Option<f64> {
	let words: Vec<&str> = s.split_whitespace().collect();
	let pair = |a: &str, b: &str| Some(amount(a)? / amount(b)?).filter(|v| v.is_finite());
	words
		.array_windows()
		.find(|&&[_, slash, _]| slash == "/")
		.and_then(|&[a, _, b]| pair(a, b))
		.or_else(|| {
			words
				.iter()
				.rev()
				.find_map(|w| w.split_once('/').and_then(|(a, b)| pair(a, b)))
		})
}

/// `abc123def456: status` of `docker pull`/`push`.
fn layer_line(s: &str) -> Option<(&str, &str)> {
	let (id, status) = s.split_once(": ")?;
	(id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some((id, status))
}

/// A compose progress line (` ✔ Container shop-web-1  Started  0.4s`): id,
/// label, state, duration.
fn compose_line(s: &str) -> Option<(String, String, State, Option<String>)> {
	let mut words: Vec<&str> = s.split_whitespace().collect();
	let glyph = words
		.first()
		.filter(|w| !w.chars().any(char::is_alphanumeric))
		.copied();
	if glyph.is_some() {
		words.remove(0);
	}
	let [kind, name, rest @ ..] = words.as_slice() else {
		return None;
	};
	if !matches!(*kind, "Network" | "Container" | "Volume" | "Image" | "Service") || rest.is_empty()
	{
		return None;
	}
	let took = rest
		.last()
		.filter(|t| {
			t.strip_suffix('s')
				.is_some_and(|n| n.parse::<f64>().is_ok())
		})
		.map(|t| t.to_string());
	let words = &rest[..rest.len() - usize::from(took.is_some())];
	let status = words.join(" ");
	let label = if status.is_empty() {
		format!("{kind} {name}")
	} else {
		format!("{kind} {name}  {status}")
	};
	let state = match words.first().map(|w| w.to_ascii_lowercase()).as_deref() {
		_ if glyph == Some("✘") => State::Failed,
		Some("error" | "unhealthy" | "failed") => State::Failed,
		Some(
			"created" | "started" | "running" | "healthy" | "pulled" | "built" | "recreated"
			| "stopped" | "removed" | "exited" | "done",
		) => State::Done,
		_ => State::Running,
	};
	Some((format!("{kind}/{name}"), label, state, took))
}

/// Everything read from a build, pull, push or compose run.
#[derive(Default)]
struct Build {
	steps:         Vec<Step>,
	layers:        Vec<Step>,
	total:         Option<usize>,
	counter:       Option<(usize, usize)>,
	summary:       Vec<(String, String)>,
	logs:          Vec<Entry>,
	errors:        Vec<Diag>,
	failed_output: Vec<String>,
	location:      Option<(String, u32, u32, String)>,
}

impl Build {
	/// A `BuildKit` plain line `#N body`.
	fn buildkit(&mut self, id: &str, body: &str) {
		if id == "0" {
			return;
		}
		let Some(step) = self.steps.iter_mut().find(|s| s.id == id) else {
			let stage = stage_total(body);
			if let Some(n) = stage {
				self.total = Some(self.total.map_or(n, |t| t.max(n)));
			}
			self.steps.push(Step::new(id, body, stage.is_some()));
			return;
		};
		if body == step.label {
			return;
		}
		if let Some(took) = body.strip_prefix("DONE ") {
			step.state = State::Done;
			step.took = Some(took.to_string());
			step.progress = None;
		} else if body == "CACHED" {
			step.state = State::Cached;
		} else if body == "CANCELED" {
			step.state = State::Canceled;
		} else if let Some(msg) = body
			.strip_prefix("ERROR: ")
			.or_else(|| body.strip_prefix("ERROR "))
		{
			step.state = State::Failed;
			step.detail = Some(msg.to_string());
		} else if let Some(p) = byte_progress(body) {
			step.progress = Some(p);
		} else {
			let text = body
				.split_once(' ')
				.filter(|(t, _)| t.parse::<f64>().is_ok())
				.map_or(body, |(_, r)| r);
			step.detail = Some(text.to_string());
		}
	}

	/// A classic-builder `Step k/n : CMD` line.
	fn classic_step(&mut self, rest: &str) -> bool {
		let Some((count, cmd)) = rest.split_once(" : ") else {
			return false;
		};
		let Some((k, n)) = count.split_once('/') else {
			return false;
		};
		let Ok(n) = n.parse::<usize>() else {
			return false;
		};
		self.finish_running();
		self.total = Some(n);
		self.steps.push(Step::new(format!("step{k}"), cmd, true));
		true
	}

	/// Marks the last running step done.
	fn finish_running(&mut self) {
		if let Some(step) = self.steps.last_mut().filter(|s| s.state == State::Running) {
			step.state = State::Done;
		}
	}

	/// A `docker pull`/`push` layer status.
	fn layer(&mut self, id: &str, status: &str) {
		let word = status
			.split('[')
			.next()
			.unwrap_or(status)
			.split_whitespace()
			.collect::<Vec<_>>()
			.join(" ");
		let state = match word.as_str() {
			"Pull complete"
			| "Already exists"
			| "Download complete"
			| "Pushed"
			| "Layer already exists" => State::Done,
			w if w.starts_with("Mounted from") => State::Done,
			_ => State::Running,
		};
		let progress = byte_progress(status);
		let at = if let Some(at) = self.layers.iter().position(|l| l.id == id) {
			at
		} else {
			self.layers.push(Step::new(id, id, false));
			self.layers.len() - 1
		};
		let layer = &mut self.layers[at];
		layer.state = state;
		layer.detail = Some(word);
		layer.progress = progress;
	}

	/// A compose resource line.
	fn compose(&mut self, (id, label, state, took): (String, String, State, Option<String>)) {
		if let Some(step) = self.steps.iter_mut().find(|s| s.id == id) {
			step.label = label;
			step.state = state;
			step.took = took.or_else(|| step.took.take());
		} else {
			let mut step = Step::new(id, label, false);
			step.state = state;
			step.took = took;
			self.steps.push(step);
		}
	}

	/// An error line as a diagnostic, with the Dockerfile location and failing
	/// output read before it.
	fn error(&mut self, message: &str) {
		let message = message.strip_prefix("failed to solve: ").unwrap_or(message);
		let (path, line, snippet) = match self.location.take() {
			Some((path, line, start, text)) => (Some(path), Some(line), Some((start, text))),
			None => (None, None, None),
		};
		self.errors.push(Diag {
			severity: Severity::Error,
			message: message.to_string(),
			path,
			line,
			snippet,
			notes: std::mem::take(&mut self.failed_output),
			..Diag::default()
		});
	}
}

/// The `n` of a `BuildKit` `[stage k/n]` step name.
fn stage_total(label: &str) -> Option<usize> {
	let inner = label.strip_prefix('[')?.split(']').next()?;
	let (k, n) = inner.split_whitespace().last()?.split_once('/')?;
	k.parse::<usize>().ok()?;
	n.parse().ok()
}

/// A registry reference printed alone (`docker.io/library/nginx:1.27`).
fn image_ref(s: &str) -> bool {
	!s.contains(char::is_whitespace)
		&& s.contains('/')
		&& s.contains(':')
		&& !s.contains("://")
		&& !s.ends_with(':')
}

/// `docker build`/`pull`/`push`, `compose up`/`build`: steps with status and
/// timing, layer meters, errors, attached logs.
fn build_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let compose = is_compose(ctx);
	let mut b = Build::default();
	let mut i = 0;
	while i < texts.len() {
		let t = texts[i];
		i += 1;
		let s = t.trim();
		if s.is_empty() {
			continue;
		}
		if let Some((id, body)) = t
			.strip_prefix('#')
			.and_then(|r| r.split_once(' '))
			.filter(|(id, _)| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
		{
			b.buildkit(id, body);
		} else if s == "------" {
			while i < texts.len() && texts[i].trim() != "------" {
				let line = texts[i].trim();
				if !line.starts_with("> ") {
					let line = line
						.split_once(' ')
						.filter(|(t, _)| t.parse::<f64>().is_ok())
						.map_or(line, |(_, r)| r);
					b.failed_output.push(line.to_string());
				}
				i += 1;
			}
			i += 1;
		} else if let Some((path, line)) = s.rsplit_once(':').filter(|(p, n)| {
			!p.contains(' ') && !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())
		}) && texts.get(i).is_some_and(|n| n.starts_with("-----"))
		{
			i += 1;
			let mut start = None;
			let mut code = Vec::new();
			while i < texts.len() && !texts[i].starts_with("-----") {
				if let Some((num, rest)) = texts[i].split_once('|') {
					start = start.or_else(|| num.trim().parse::<u32>().ok());
					let rest = rest.strip_prefix(' ').unwrap_or(rest);
					code.push(
						rest
							.strip_prefix(">>> ")
							.or_else(|| rest.strip_prefix("    "))
							.unwrap_or(rest),
					);
				}
				i += 1;
			}
			i += 1;
			b.location = Some((
				path.to_string(),
				line.parse().unwrap_or(0),
				start.unwrap_or(1),
				code.join("\n"),
			));
		} else if let Some(msg) = s
			.strip_prefix("ERROR: ")
			.or_else(|| s.strip_prefix("Error response from daemon: "))
		{
			b.error(msg);
		} else if let Some(rest) = s.strip_prefix("Step ")
			&& b.classic_step(rest)
		{
		} else if let Some(rest) = s.strip_prefix("---> ") {
			if rest == "Using cache" {
				if let Some(step) = b.steps.last_mut() {
					step.state = State::Cached;
				}
			} else if !rest.starts_with("Running in") {
				b.finish_running();
			}
		} else if s.starts_with("The command '") && s.contains("returned a non-zero code") {
			if let Some(step) = b.steps.last_mut() {
				step.state = State::Failed;
			}
			b.error(s);
		} else if let Some(x) = s.strip_prefix("Successfully built ") {
			b.summary
				.push((stencil_i18n::tr!("cloud.built").into_owned(), x.into()));
		} else if let Some(x) = s.strip_prefix("Successfully tagged ") {
			b.summary
				.push((stencil_i18n::tr!("cloud.tagged").into_owned(), x.into()));
		} else if let Some((id, st)) = layer_line(s) {
			b.layer(id, st);
		} else if let Some(x) = s.strip_prefix("Digest: ") {
			b.summary
				.push((stencil_i18n::tr!("cloud.digest").into_owned(), x.into()));
		} else if let Some(x) = s.strip_prefix("Status: ") {
			b.summary
				.push((stencil_i18n::tr!("cloud.status").into_owned(), x.into()));
		} else if let Some((tag, from)) = s.split_once(": Pulling from ") {
			b.summary
				.push((stencil_i18n::tr!("cloud.from").into_owned(), format!("{from}:{tag}")));
		} else if let Some(repo) = s.strip_prefix("The push refers to repository ") {
			b.summary.push((
				stencil_i18n::tr!("cloud.repository").into_owned(),
				repo.trim_matches(['[', ']']).into(),
			));
		} else if let Some((_, rest)) = s.split_once(": digest: ") {
			b.summary.push((
				stencil_i18n::tr!("cloud.digest").into_owned(),
				rest.split_whitespace().next().unwrap_or(rest).into(),
			));
		} else if let Some(rest) = s.strip_prefix("[+] ") {
			b.counter = rest
				.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
				.find_map(|w| {
					w.split_once('/')
						.and_then(|(a, n)| Some((a.parse().ok()?, n.parse().ok()?)))
				});
		} else if let Some(line) = compose_line(s) {
			b.compose(line);
		} else if s.starts_with("Attaching to ")
			|| s.starts_with("Removing intermediate container")
			|| s.starts_with("Sending build context")
		{
		} else if compose && let Some((service, code)) = s.split_once(" exited with code ") {
			let failed = code.trim() != "0";
			b.logs.push(Entry {
				service: Some(service.to_string()),
				time:    None,
				level:   Some(if failed { Level::Error } else { Level::Info }),
				message: stencil_i18n::tr!("cloud.exit_code", code = code),
			});
		} else if compose && service_prefix(t).is_some() {
			b.logs.push(entry(t, true));
		} else if image_ref(s) {
			b.summary
				.push((stencil_i18n::tr!("cloud.image").into_owned(), s.into()));
		} else if let Some(step) = b.steps.last_mut().filter(|s| s.state == State::Running) {
			step.detail = Some(s.to_string());
		}
	}
	let mut out = Vec::new();
	let stages = b.steps.iter().filter(|s| s.stage).count();
	let progress = match (b.counter, b.total) {
		(Some((a, n)), _) if n > 0 => Some((a, n)),
		(_, Some(n)) if stages > 0 => {
			let done = b
				.steps
				.iter()
				.filter(|s| s.stage && matches!(s.state, State::Done | State::Cached))
				.count();
			Some((done, n.max(stages)))
		},
		_ => None,
	};
	if let Some((done, n)) = progress {
		out.push(build::progress(Some(done as f64 / n as f64), vec![
			span(format!("{done}/{n}"), "num"),
			span(stencil_i18n::tr!("cloud.steps"), "muted"),
		]));
	}
	if !b.steps.is_empty() {
		out.push(build::list(
			b.steps
				.iter()
				.take(MAX_ROWS)
				.map(|s| s.item(status))
				.collect(),
		));
	}
	let transfers: Vec<Node> = b
		.steps
		.iter()
		.filter(|s| s.state == State::Running && s.progress.is_some())
		.map(|s| build::progress(s.progress, vec![span(s.label.as_str(), "")]))
		.chain(b.layers.iter().map(|l| {
			let (tone, _) = l.tone(None);
			let value = if l.state == State::Done {
				Some(1.0)
			} else {
				l.progress.or(Some(0.0))
			};
			let mut label = vec![span(l.id.as_str(), "muted")];
			if let Some(d) = &l.detail {
				label.extend([span(" ", ""), span(d.as_str(), tone)]);
			}
			build::progress(value, label).key(l.id.as_str())
		}))
		.collect();
	if !transfers.is_empty() {
		out.push(build::col(transfers));
	}
	out.extend(
		b.errors
			.iter()
			.map(|d| build::diagnostic(d, ctx.cwd.as_deref())),
	);
	if !b.summary.is_empty() {
		out.push(build::kv(
			b.summary
				.into_iter()
				.map(|(k, v)| (vec![span(k, "")], vec![span(v, "")]))
				.collect(),
		));
	}
	if let Some(table) = log_table(&b.logs) {
		out.push(build::section(vec![span(stencil_i18n::tr!("cloud.logs"), "strong")], vec![table]));
	}
	(!out.is_empty()).then(|| build::col(out))
}

/// A resource change of a Terraform plan.
struct Change<'a> {
	address: &'a str,
	action:  &'static str,
	reason:  Vec<&'a str>,
	body:    Vec<&'a str>,
}

/// A resource operation of a Terraform apply.
struct Op<'a> {
	address: &'a str,
	verb:    &'static str,
	state:   State,
	took:    Option<&'a str>,
	id:      Option<&'a str>,
}

/// Tone of a plan action badge.
fn action_tone(action: &str) -> &'static str {
	match action {
		"create" => "success",
		"update" => "warning",
		"destroy" | "replace" => "error",
		"read" | "move" | "import" | "drift" => "info",
		_ => "muted",
	}
}

/// `# address will be created`-style change headers: address and action.
fn change_head(s: &str) -> Option<(&str, &'static str)> {
	let rest = s.strip_prefix("# ")?;
	if rest.starts_with('(') {
		return None;
	}
	let (address, phrase) = rest.split_once(' ')?;
	let action = [
		("will be created", "create"),
		("will be updated in-place", "update"),
		("will be destroyed", "destroy"),
		("must be replaced", "replace"),
		("will be replaced", "replace"),
		("will be read during apply", "read"),
		("has moved to", "move"),
		("will be imported", "import"),
		("will no longer be managed", "forget"),
		("has changed", "drift"),
		("has been deleted", "drift"),
	]
	.into_iter()
	.find(|(p, _)| phrase.contains(p))?
	.1;
	Some((address, action))
}

/// Spans of a plan attribute line: the change sign and line toned, `(known
/// after apply)` muted, `# forces replacement` as an error.
fn attr_spans(line: &str) -> Vec<Span> {
	let body = line.trim_start();
	let indent = &line[..line.len() - body.len()];
	if body.starts_with("# (") {
		return vec![span(line, "muted mono")];
	}
	let (sign, rest, tone) = [
		("-/+ ", "del"),
		("+/- ", "del"),
		("<= ", "info"),
		("+ ", "ins"),
		("- ", "del"),
		("~ ", "warning"),
	]
	.into_iter()
	.find_map(|(sign, tone)| body.strip_prefix(sign).map(|rest| (sign, rest, tone)))
	.unwrap_or(("", body, ""));
	let line_style = style(tone, "mono");
	let mut spans = vec![span(format!("{indent}{sign}"), &line_style)];
	let (main, forces) = match rest.split_once(" # forces replacement") {
		Some((main, _)) => (main, true),
		None => (rest, false),
	};
	let mut parts = main.split("(known after apply)").peekable();
	while let Some(part) = parts.next() {
		if !part.is_empty() {
			spans.push(span(part, &line_style));
		}
		if parts.peek().is_some() {
			spans.push(span(stencil_i18n::tr!("cloud.known_after_apply"), "muted em mono"));
		}
	}
	if forces {
		spans.push(span(stencil_i18n::tr!("cloud.forces_replacement"), "error mono"));
	}
	spans
}

/// A change's attribute lines, without the `resource "…" {` opener and closing
/// brace, dedented.
fn attr_nodes(body: &[&str]) -> Vec<Node> {
	let opener = |l: &&str| {
		l.trim_end().ends_with('{') && (l.contains("resource \"") || l.contains("data \""))
	};
	let skip = usize::from(body.first().is_some_and(opener));
	let end =
		body.len() - usize::from(body.len() > skip && body.last().is_some_and(|l| l.trim() == "}"));
	let lines = &body[skip..end];
	let base = lines
		.iter()
		.filter(|l| !l.trim().is_empty())
		.map(|l| indent(l))
		.min()
		.unwrap_or(0);
	lines
		.iter()
		.map(|l| build::text(attr_spans(l.get(base..).unwrap_or_else(|| l.trim_start()))))
		.collect()
}

/// `Plan: 2 to add, …` / `Resources: 1 added, …` as toned count badges after
/// `head`.
fn counts(head: impl Into<String>, rest: &str) -> Node {
	let mut kids = vec![build::text(vec![span(head, "strong")])];
	for part in rest.trim_end_matches('.').split(", ") {
		let n = part
			.split_whitespace()
			.next()
			.and_then(|n| n.parse::<u32>().ok())
			.unwrap_or(0);
		let verb = part.split_whitespace().last().unwrap_or("");
		let tone = match verb {
			_ if n == 0 => "muted",
			"add" | "added" => "success",
			"change" | "changed" => "warning",
			"destroy" | "destroyed" => "error",
			_ => "info",
		};
		kids.push(build::badge(part, tone));
	}
	build::row(kids)
}

/// A Terraform `Error:`/`Warning:` block (box drawing stripped) as a
/// diagnostic.
fn tf_diag(body: &[&str]) -> Option<Diag> {
	let first = body
		.iter()
		.position(|l| l.starts_with("Error: ") || l.starts_with("Warning: "))?;
	let (severity, message) = match body[first].split_once(": ")? {
		("Error", m) => (Severity::Error, m),
		(_, m) => (Severity::Warning, m),
	};
	let mut d = Diag { severity, message: message.to_string(), ..Diag::default() };
	let mut code: Vec<&str> = Vec::new();
	let mut start = None;
	let mut para = String::new();
	for line in &body[first + 1..] {
		let t = line.trim();
		if let Some(loc) = t.strip_prefix("on ").and_then(|r| r.split_once(" line ")) {
			d.path = Some(loc.0.to_string());
			d.line = loc
				.1
				.split(|c: char| !c.is_ascii_digit())
				.next()
				.and_then(|n| n.parse().ok());
		} else if let Some((num, text)) = t
			.split_once(':')
			.filter(|(n, _)| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
		{
			start = start.or_else(|| num.parse().ok());
			code.push(text.strip_prefix(' ').unwrap_or(text));
		} else if t.is_empty() {
			if !para.is_empty() {
				d.notes.push(std::mem::take(&mut para));
			}
		} else if !t.starts_with("with ") {
			let t = t.trim_start_matches(['├', '│', '─']).trim();
			if !t.is_empty() {
				if !para.is_empty() {
					para.push(' ');
				}
				para.push_str(t);
			}
		}
	}
	if !para.is_empty() {
		d.notes.push(para);
	}
	if let Some(start) = start {
		d.snippet = Some((start, code.join("\n")));
	}
	Some(d)
}

/// A `address: Creating...`-style apply progress line.
fn apply_op(s: &str) -> Option<Op<'_>> {
	let (address, rest) = s.split_once(": ")?;
	if address.contains(' ') || !address.contains('.') {
		return None;
	}
	let (verb, state) = [
		("Creating...", "create", State::Running),
		("Still creating...", "create", State::Running),
		("Creation complete after ", "create", State::Done),
		("Creation errored after ", "create", State::Failed),
		("Modifying...", "update", State::Running),
		("Still modifying...", "update", State::Running),
		("Modifications complete after ", "update", State::Done),
		("Destroying...", "destroy", State::Running),
		("Still destroying...", "destroy", State::Running),
		("Destruction complete after ", "destroy", State::Done),
		("Destruction errored after ", "destroy", State::Failed),
	]
	.into_iter()
	.find(|(p, ..)| rest.starts_with(p))
	.map(|(_, v, s)| (v, s))?;
	let took = rest
		.split_once(" after ")
		.and_then(|(_, r)| r.split_whitespace().next())
		.or_else(|| {
			rest
				.split_once('[')
				.and_then(|(_, r)| r.strip_suffix(" elapsed]"))
		});
	let id = rest
		.split_once("[id=")
		.and_then(|(_, r)| r.split_once(']'))
		.map(|(id, _)| id);
	Some(Op { address, verb, state, took, id })
}

/// `terraform`/`tofu` `plan`/`apply`: a card per resource change, apply
/// progress, errors and summary counts.
fn plan(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let mut changes: Vec<Change> = Vec::new();
	let mut outputs: Vec<&str> = Vec::new();
	let mut ops: Vec<Op> = Vec::new();
	let mut diags: Vec<Diag> = Vec::new();
	let mut summary: Option<Node> = None;
	let mut i = 0;
	while i < texts.len() {
		let t = texts[i];
		i += 1;
		let s = t.trim();
		if s.starts_with('╷') || s.starts_with("Error: ") || s.starts_with("Warning: ") {
			let boxed = s.starts_with('╷');
			let mut body = if boxed { Vec::new() } else { vec![s] };
			while i < texts.len() {
				let u = texts[i].trim_start();
				if boxed && u.starts_with('╵') {
					i += 1;
					break;
				}
				if !boxed && (u.starts_with("Error: ") || u.starts_with("Warning: ")) {
					break;
				}
				let u = if boxed {
					u.strip_prefix('│')
						.map_or(u, |r| r.strip_prefix(' ').unwrap_or(r))
				} else {
					texts[i]
				};
				body.push(u);
				i += 1;
			}
			diags.extend(tf_diag(&body));
		} else if let Some((address, action)) = change_head(s) {
			let mut change = Change { address, action, reason: Vec::new(), body: Vec::new() };
			while i < texts.len() && !texts[i].trim().is_empty() {
				let u = texts[i];
				match u.trim().strip_prefix("# (") {
					Some(reason) if change.body.is_empty() => {
						change.reason.push(reason.trim_end_matches(')'));
					},
					_ => change.body.push(u),
				}
				i += 1;
			}
			changes.push(change);
		} else if s == "Changes to Outputs:" {
			while i < texts.len() && !texts[i].trim().is_empty() {
				outputs.push(texts[i]);
				i += 1;
			}
		} else if let Some(rest) = s.strip_prefix("Plan: ") {
			summary = Some(counts(stencil_i18n::tr!("cloud.plan"), rest));
		} else if let Some(rest) = s.strip_prefix("No changes.") {
			summary = Some(build::row(vec![
				build::badge(stencil_i18n::tr!("cloud.no_changes"), "success"),
				build::text(vec![span(rest.trim(), "muted")]),
			]));
		} else if let Some((head, rest)) = s.split_once(" Resources: ") {
			summary = Some(counts(head.trim_end_matches('!'), rest));
		} else if let Some(op) = apply_op(s) {
			match ops.iter_mut().find(|o| o.address == op.address) {
				Some(o) => {
					o.verb = op.verb;
					o.state = op.state;
					o.took = op.took.or(o.took);
					o.id = op.id.or(o.id);
				},
				None => ops.push(op),
			}
		}
	}
	let mut out: Vec<Node> = changes
		.iter()
		.take(MAX_ROWS)
		.map(|c| {
			let tone = action_tone(c.action);
			let mut badge_row = vec![build::badge(c.action, tone)];
			if !c.reason.is_empty() {
				badge_row.push(build::text(vec![span(c.reason.join("; "), "muted")]));
			}
			let mut kids = vec![build::row(badge_row)];
			kids.extend(attr_nodes(&c.body));
			build::card(vec![span(c.address, "strong")], kids)
				.prop("variant", "bare")
				.tone(tone)
				.key(c.address)
		})
		.collect();
	if changes.len() > MAX_ROWS {
		out.push(build::overflow(changes.len() - MAX_ROWS));
	}
	if !outputs.is_empty() {
		out.push(build::section(
			vec![span(stencil_i18n::tr!("cloud.changes_to_outputs"), "strong")],
			attr_nodes(&outputs),
		));
	}
	if !ops.is_empty() {
		let items = ops
			.iter()
			.map(|o| {
				let tone = match o.state {
					State::Done => "success",
					State::Failed => "error",
					_ if status.is_some_and(|s| s != 0) => "error",
					_ if status.is_some() => "muted",
					_ => "pending",
				};
				let word = match (o.verb, o.state) {
					("create", State::Done) => "created",
					("update", State::Done) => "updated",
					("destroy", State::Done) => "destroyed",
					("create", _) => "creating",
					("update", _) => "modifying",
					_ => "destroying",
				};
				let mut detail = vec![span(word, &style(tone, "strong"))];
				if let Some(id) = o.id {
					detail.extend([span(" ", ""), span(id, "muted")]);
				}
				Item {
					label: vec![span(o.address, "")],
					detail,
					value: o.took.iter().map(|t| span(*t, "muted num")).collect(),
					tone: Some(tone),
					..Item::default()
				}
			})
			.collect();
		out.push(build::list(items));
	}
	out.extend(
		diags
			.iter()
			.map(|d| build::diagnostic(d, ctx.cwd.as_deref())),
	);
	out.extend(summary);
	(!out.is_empty()).then(|| build::col(out))
}

/// Whether `v` is a scalar JSON value worth a table cell.
const fn is_scalar(v: &Value) -> bool {
	matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// Spans of a scalar JSON cell under `key`.
fn scalar_spans(key: &str, v: Option<&Value>) -> Vec<Span> {
	let lower = key.to_ascii_lowercase();
	match v {
		Some(Value::String(s)) if lower.contains("status") || lower.contains("state") => {
			status_spans(s)
		},
		Some(Value::String(s)) if lower.ends_with("name") || lower.ends_with("id") => {
			vec![span(s.as_str(), "strong")]
		},
		Some(Value::String(s)) => vec![span(s.as_str(), "")],
		Some(Value::Number(n)) => vec![span(n.to_string(), "num")],
		Some(Value::Bool(b)) => vec![span(b.to_string(), "accent")],
		Some(Value::Null) => vec![span(stencil_i18n::tr!("cloud.null"), "muted")],
		_ => Vec::new(),
	}
}

/// The list of objects a cloud CLI answered with: a top-level array, or the one
/// array-of-objects field of an object.
fn object_list(doc: &Value) -> Option<(Option<&str>, &Vec<Value>)> {
	match doc {
		Value::Array(_) => Some((None, list(doc)?)),
		Value::Object(o) => {
			let mut lists = o.iter().filter_map(|(k, v)| Some((k.as_str(), list(v)?)));
			let (key, items) = lists.next()?;
			lists.next().is_none().then_some((Some(key), items))
		},
		_ => None,
	}
}

/// `v` when it is a non-empty array of objects.
fn list(v: &Value) -> Option<&Vec<Value>> {
	v.as_array()
		.filter(|a| !a.is_empty() && a.iter().all(Value::is_object))
}

/// `aws`/`gcloud`/`az` JSON: the tree; a list of objects as a table of its
/// first six scalar fields with the tree collapsed below.
fn cloud_json(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let doc: Value = serde_json::from_str(&joined(lines)).ok()?;
	let tree = parse::json_tree_from_docs(std::slice::from_ref(&doc))?;
	let Some((label, items)) = object_list(&doc) else {
		return Some(tree);
	};
	let mut keys: Vec<&str> = Vec::new();
	for (k, v) in items.iter().filter_map(Value::as_object).flatten() {
		if keys.len() < 6 && is_scalar(v) && !keys.contains(&k.as_str()) {
			keys.push(k.as_str());
		}
	}
	if keys.is_empty() {
		return Some(tree);
	}
	let cols = keys
		.iter()
		.enumerate()
		.map(|(j, k)| Col::new(IDS[j], *k))
		.collect();
	let rows: Vec<Vec<Vec<Span>>> = items
		.iter()
		.take(MAX_ROWS)
		.map(|item| keys.iter().map(|k| scalar_spans(k, item.get(*k))).collect())
		.collect();
	let mut out = Vec::new();
	if let Some(label) = label {
		out.push(build::text(vec![
			span(label, "strong"),
			span(format!(" {}", items.len()), "muted"),
		]));
	}
	out.push(with_overflow(build::table(cols, rows), items.len()));
	out.push(tree_toggle(tree));
	Some(build::col(out))
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use serde_json::Value;
	use stencil_term::Invocation;

	use super::*;
	use crate::testing::{find, recognize, view};

	/// The final view of `line` over `output`.
	fn run(line: &str, output: &str, status: i32) -> Node {
		let run = Invocation { line, typed: line, cwd: Some(Path::new("/tmp")) };
		let cmd = Command::parse(&run).expect("simple command");
		view(open(&cmd).expect("recognized"), output, status).expect("a view")
	}

	/// Spans of the cell under `head` in row `row` of `table`.
	fn cell_at<'a>(table: &'a Node, row: usize, head: &str) -> &'a [Value] {
		let cols = table["p"]["cols"].as_array().expect("cols");
		let id = cols.iter().find(|c| c["head"] == head).expect("column")["id"]
			.as_str()
			.expect("id");
		table["p"]["rows"][row]["cells"][id]
			.as_array()
			.expect("cell")
	}

	/// Style of span `i`.
	fn style_of(spans: &[Value], i: usize) -> &str {
		spans[i]["s"].as_str().unwrap_or("")
	}

	/// The text of `spans` joined.
	fn text_of(spans: &[Value]) -> String {
		spans.iter().filter_map(|s| s["t"].as_str()).collect()
	}

	#[test]
	fn docker_ps_tones_status_health_and_splits_ports() {
		let node = run("docker ps -a", include_str!("../tests/fixtures/cloud/docker_ps.txt"), 0);
		let table = find(&node, "table")[0];
		let status = |row| cell_at(table, row, "STATUS");
		assert_eq!(style_of(status(0), 0), "success strong");
		assert_eq!(
			(text_of(&status(0)[2..3]), style_of(status(0), 2)),
			("(healthy)".into(), "success")
		);
		assert_eq!(style_of(status(1), 2), "error");
		assert_eq!(style_of(status(2), 0), "warning strong");
		assert_eq!(style_of(status(3), 0), "error strong");
		assert_eq!(style_of(status(4), 0), "muted strong");
		let ports = cell_at(table, 3, "PORTS");
		let chips: Vec<&str> = ports
			.iter()
			.filter(|s| s["s"] == "code")
			.filter_map(|s| s["t"].as_str())
			.collect();
		assert_eq!(chips, ["0.0.0.0:3306->3306/tcp", "[::]:3306->3306/tcp", "33060/tcp"]);
		assert!(cell_at(table, 2, "PORTS").is_empty());
		assert_eq!(text_of(cell_at(table, 0, "NAMES")), "web-1");
	}

	#[test]
	fn docker_images_scale_size_bars_to_the_largest() {
		let node = run("docker images", include_str!("../tests/fixtures/cloud/docker_images.txt"), 0);
		let table = find(&node, "table")[0];
		assert_eq!(text_of(&cell_at(table, 0, "SIZE")[..1]), "████████");
		let small = text_of(&cell_at(table, 4, "SIZE")[..1]);
		assert!(small.trim().chars().count() == 1, "{small:?}");
		assert_eq!(style_of(cell_at(table, 4, "REPOSITORY"), 0), "muted");
	}

	#[test]
	fn docker_stats_bars_percentages_by_load() {
		let node = run(
			"docker stats --no-stream",
			include_str!("../tests/fixtures/cloud/docker_stats.txt"),
			0,
		);
		let table = find(&node, "table")[0];
		assert_eq!(style_of(cell_at(table, 0, "CPU %"), 0), "success");
		assert_eq!(style_of(cell_at(table, 1, "CPU %"), 0), "error");
		assert_eq!(style_of(cell_at(table, 1, "MEM %"), 0), "error");
	}

	#[test]
	fn kubectl_get_all_namespaces_tones_status_ready_and_restarts() {
		let node = run(
			"kubectl get pods -A",
			include_str!("../tests/fixtures/cloud/kubectl_get_pods_all.txt"),
			0,
		);
		let table = find(&node, "table")[0];
		let status: Vec<&str> = (0..8)
			.map(|r| style_of(cell_at(table, r, "STATUS"), 0))
			.collect();
		assert_eq!(status, [
			"success strong",
			"success strong",
			"error strong",
			"muted strong",
			"error strong",
			"warning strong",
			"success strong",
			"warning strong"
		]);
		assert_eq!(style_of(cell_at(table, 0, "READY"), 0), "success");
		assert_eq!(style_of(cell_at(table, 1, "READY"), 0), "warning");
		assert_eq!(style_of(cell_at(table, 0, "RESTARTS"), 0), "muted");
		assert_eq!(style_of(cell_at(table, 1, "RESTARTS"), 0), "warning");
		assert_eq!(text_of(cell_at(table, 6, "NAMESPACE")), "kube-system");
		assert_eq!(style_of(cell_at(table, 6, "NAMESPACE"), 0), "muted");
	}

	#[test]
	fn kubectl_get_several_kinds_makes_a_section_per_kind() {
		let node = run(
			"kubectl get pods,svc",
			include_str!("../tests/fixtures/cloud/kubectl_get_multi.txt"),
			0,
		);
		let heads: Vec<String> = find(&node, "section")
			.iter()
			.map(|s| text_of(s["p"]["head"].as_array().unwrap()))
			.collect();
		assert_eq!(heads, ["pod 2", "service 2"]);
		let services = find(&node, "table")[1];
		let ports: Vec<&str> = cell_at(services, 1, "PORT(S)")
			.iter()
			.filter(|s| s["s"] == "code")
			.filter_map(|s| s["t"].as_str())
			.collect();
		assert_eq!(ports, ["80:31380/TCP", "443:31390/TCP"]);
	}

	#[test]
	fn kubectl_top_shows_meters_with_thresholds_only_for_percentages() {
		let nodes =
			run("kubectl top nodes", include_str!("../tests/fixtures/cloud/kubectl_top_nodes.txt"), 0);
		let meters = find(&nodes, "meter");
		let values: Vec<f64> = meters
			.iter()
			.map(|m| m["p"]["value"].as_f64().unwrap())
			.collect();
		assert_eq!(values, [0.12, 0.52, 0.92, 0.95]);
		assert!(meters.iter().all(|m| m["p"]["thresholds"]["bad"] == 0.9));
		let pods =
			run("kubectl top pods", include_str!("../tests/fixtures/cloud/kubectl_top_pods.txt"), 0);
		let meters = find(&pods, "meter");
		assert_eq!(meters[2]["p"]["value"].as_f64(), Some(1.0));
		assert!(meters.iter().all(|m| m["p"].get("thresholds").is_none()));
	}

	#[test]
	fn kubectl_describe_reads_fields_sections_and_warning_events() {
		let node = run(
			"kubectl describe pod worker-5c8f7b9d44-lq7wn",
			include_str!("../tests/fixtures/cloud/kubectl_describe_pod.txt"),
			0,
		);
		assert_eq!(node["k"], "card");
		assert_eq!(
			text_of(node["p"]["head"].as_array().unwrap()),
			"worker-5c8f7b9d44-lq7wn  default"
		);
		let top = &node["c"][0]["p"]["items"];
		let labels = top
			.as_array()
			.unwrap()
			.iter()
			.find(|i| i["k"][0]["t"] == "Labels")
			.expect("labels");
		assert_eq!(
			text_of(labels["v"].as_array().unwrap()),
			"app=worker pod-template-hash=5c8f7b9d44"
		);
		let sections: Vec<String> = find(&node, "section")
			.iter()
			.map(|s| text_of(s["p"]["head"].as_array().unwrap()))
			.collect();
		for name in
			["Containers", "worker", "Environment", "Mounts", "Conditions", "Volumes", "Events"]
		{
			assert!(sections.iter().any(|s| s == name), "{name} in {sections:?}");
		}
		let tables = find(&node, "table");
		let conditions = tables[0];
		assert_eq!(text_of(cell_at(conditions, 2, "Type")), "Ready");
		assert_eq!(style_of(cell_at(conditions, 2, "Status"), 0), "warning strong");
		let events = tables[1];
		assert_eq!(events["p"]["rows"].as_array().unwrap().len(), 3);
		assert_eq!(style_of(cell_at(events, 2, "Type"), 0), "warning strong");
		assert_eq!(style_of(cell_at(events, 2, "Message"), 0), "warning");
		assert_eq!(style_of(cell_at(events, 0, "Type"), 0), "muted");
		assert_eq!(text_of(cell_at(events, 1, "Age")), "63m (x5 over 65m)");
	}

	#[test]
	fn kubectl_get_json_list_is_a_table_beside_a_collapsed_tree() {
		let node = run(
			"kubectl get pods -o json",
			include_str!("../tests/fixtures/cloud/kubectl_get_list.json"),
			0,
		);
		let table = find(&node, "table")[0];
		assert_eq!(text_of(cell_at(table, 1, "Name")), "worker-5c8f7b9d44-lq7wn");
		assert_eq!(style_of(cell_at(table, 1, "Status"), 0), "warning strong");
		let toggle = find(&node, "section")[0];
		assert_eq!(toggle["p"]["collapsed"], true);
		assert_eq!(find(toggle, "tree").len(), 1);
		let yaml = run("kubectl get pod web -o yaml", "apiVersion: v1\nkind: Pod\n", 0);
		assert_eq!((yaml["k"].as_str(), yaml["p"]["lang"].as_str()), (Some("code"), Some("yaml")));
	}

	#[test]
	fn helm_list_and_status() {
		let list = run("helm list -A", include_str!("../tests/fixtures/cloud/helm_list.txt"), 0);
		let table = find(&list, "table")[0];
		let tones: Vec<&str> = (0..3)
			.map(|r| style_of(cell_at(table, r, "STATUS"), 0))
			.collect();
		assert_eq!(tones, ["success strong", "error strong", "warning strong"]);
		let status =
			run("helm status web", include_str!("../tests/fixtures/cloud/helm_status.txt"), 0);
		let items = find(&status, "kv")[0]["p"]["items"].as_array().unwrap();
		assert_eq!(items[1]["k"][0]["t"], "Last deployed");
		let state = items
			.iter()
			.find(|i| i["k"][0]["t"] == "Status")
			.expect("status");
		assert_eq!(state["v"][0]["s"], "success strong");
		let md = find(&status, "md")[0]["p"]["text"].as_str().unwrap();
		assert!(md.starts_with("1. Get the application URL"));
	}

	#[test]
	fn helm_status_keeps_fields_starting_with_non_ascii_text() {
		let status = run("helm status web", "ÉTAT: déployé\n", 0);
		let item = &find(&status, "kv")[0]["p"]["items"][0];
		assert_eq!(item["k"][0]["t"], "État");
		assert_eq!(item["v"][0]["t"], "déployé");
	}

	#[test]
	fn terraform_plan_cards_actions_attributes_and_summary() {
		let node = run("terraform plan", include_str!("../tests/fixtures/cloud/tf_plan.txt"), 0);
		let cards = find(&node, "card");
		let actions: Vec<(&str, &str)> = cards
			.iter()
			.map(|c| {
				(
					c["p"]["head"][0]["t"].as_str().unwrap(),
					find(c, "badge")[0]["p"]["text"].as_str().unwrap(),
				)
			})
			.collect();
		assert_eq!(actions, [
			("aws_instance.web", "replace"),
			("aws_s3_bucket.logs", "create"),
			("aws_security_group.web", "update"),
			("aws_iam_role.legacy", "destroy")
		]);
		let replace = cards[0];
		assert_eq!(
			(replace["p"]["tone"].as_str(), replace["p"]["variant"].as_str()),
			(Some("error"), Some("bare"))
		);
		let lines = find(replace, "text");
		let ami = lines
			.iter()
			.map(|t| t["p"]["spans"].as_array().unwrap())
			.find(|s| text_of(s).contains("ami "))
			.expect("ami line");
		assert_eq!(style_of(ami, 0), "warning mono");
		assert_eq!(ami.last().unwrap()["s"], "error mono");
		assert!(
			!lines
				.iter()
				.any(|t| text_of(t["p"]["spans"].as_array().unwrap()).contains("resource \""))
		);
		let known = find(cards[1], "text")
			.iter()
			.flat_map(|t| t["p"]["spans"].as_array().unwrap().clone())
			.find(|s| s["t"] == "(known after apply)");
		assert_eq!(known.expect("known after apply")["s"], "muted em mono");
		let summary: Vec<(String, String)> =
			find(node["c"].as_array().unwrap().last().unwrap(), "badge")
				.iter()
				.map(|b| {
					(b["p"]["text"].as_str().unwrap().into(), b["p"]["tone"].as_str().unwrap().into())
				})
				.collect();
		assert_eq!(summary, [
			("2 to add".into(), "success".into()),
			("1 to change".into(), "warning".into()),
			("2 to destroy".into(), "error".into())
		]);
		let outputs = find(&node, "section");
		assert_eq!(text_of(outputs[0]["p"]["head"].as_array().unwrap()), "Changes to Outputs");
	}

	#[test]
	fn terraform_apply_tracks_operations_and_lifts_errors() {
		let node = run(
			"terraform apply -auto-approve",
			include_str!("../tests/fixtures/cloud/tf_apply.txt"),
			1,
		);
		let items = find(&node, "item");
		let rows: Vec<(&str, &str, String)> = items
			.iter()
			.map(|i| {
				(
					i["p"]["label"][0]["t"].as_str().unwrap(),
					i["p"]["tone"].as_str().unwrap(),
					text_of(i["p"]["value"].as_array().map_or(&[][..], |v| v)),
				)
			})
			.collect();
		assert_eq!(rows, [
			("aws_s3_bucket.logs", "success", "12s".to_string()),
			("aws_security_group.web", "success", "2s".to_string()),
			("aws_iam_role.legacy", "error", String::new()),
			("aws_instance.web", "error", String::new())
		]);
		let diag = find(&node, "card")
			.into_iter()
			.find(|c| c["p"]["tone"] == "error")
			.expect("diagnostic");
		assert!(text_of(diag["p"]["head"].as_array().unwrap()).contains("creating EC2 Instance"));
		let code = find(diag, "code")[0];
		assert_eq!((code["p"]["start"].as_u64(), code["p"]["lang"].as_str()), (Some(12), Some("tf")));
		assert!(
			find(diag, "text")
				.iter()
				.any(|t| text_of(t["p"]["spans"].as_array().unwrap())
					== "Check that the AMI exists in the selected region.")
		);
	}

	#[test]
	fn terraform_no_changes_is_one_badge() {
		let node = run("tofu plan", include_str!("../tests/fixtures/cloud/tf_no_changes.txt"), 0);
		let badges = find(&node, "badge");
		assert_eq!(badges.len(), 1);
		assert_eq!(
			(badges[0]["p"]["text"].as_str(), badges[0]["p"]["tone"].as_str()),
			(Some("No changes"), Some("success"))
		);
		assert!(find(&node, "card").is_empty());
	}

	#[test]
	fn buildkit_plain_steps_progress_and_dockerfile_error() {
		let node = run(
			"docker build -t app .",
			include_str!("../tests/fixtures/cloud/buildkit_plain.txt"),
			1,
		);
		let steps: Vec<(String, &str, String)> = find(&node, "item")
			.iter()
			.map(|i| {
				let p = &i["p"];
				(
					text_of(p["label"].as_array().unwrap()),
					p["tone"].as_str().unwrap(),
					text_of(p["value"].as_array().map_or(&[][..], |v| v)),
				)
			})
			.collect();
		assert_eq!(steps.len(), 9);
		assert_eq!(steps[5], ("[2/5] WORKDIR /app".into(), "muted", String::new()));
		assert_eq!(
			steps[7],
			(
				"[4/5] RUN pip install --no-cache-dir -r requirements.txt".into(),
				"success",
				"3.2s".into()
			)
		);
		assert_eq!(steps[8].1, "error");
		let progress = find(&node, "progress")[0];
		assert_eq!(progress["p"]["value"].as_f64(), Some(0.8));
		assert_eq!(text_of(progress["p"]["label"].as_array().unwrap()), "4/5 steps");
		let diag = find(&node, "card")[0];
		assert!(
			text_of(diag["p"]["head"].as_array().unwrap())
				.contains("process \"/bin/sh -c python -m compileall -q app && false\"")
		);
		let code = find(diag, "code")[0];
		assert_eq!(code["p"]["start"].as_u64(), Some(7));
		assert_eq!(code["p"]["marks"][0]["line"].as_u64(), Some(9));
		assert_eq!(
			code["p"]["text"].as_str().unwrap().lines().nth(2),
			Some("RUN python -m compileall -q app && false")
		);
		assert!(
			find(diag, "text")
				.iter()
				.any(|t| text_of(t["p"]["spans"].as_array().unwrap()) == "compiling app")
		);
	}

	#[test]
	fn classic_builder_steps_cache_and_summary() {
		let node =
			run("docker build .", include_str!("../tests/fixtures/cloud/docker_build_classic.txt"), 0);
		let tones: Vec<&str> = find(&node, "item")
			.iter()
			.map(|i| i["p"]["tone"].as_str().unwrap())
			.collect();
		assert_eq!(tones, ["success", "muted", "success", "success"]);
		let summary = find(&node, "kv")[0]["p"]["items"].as_array().unwrap();
		assert_eq!(summary[1]["v"][0]["t"], "acme/app:dev");
	}

	#[test]
	fn docker_pull_layers_as_progress() {
		let node =
			run("docker pull nginx:1.27", include_str!("../tests/fixtures/cloud/docker_pull.txt"), 0);
		let layers: Vec<f64> = find(&node, "progress")
			.iter()
			.map(|p| p["p"]["value"].as_f64().unwrap())
			.collect();
		assert_eq!(layers.len(), 4);
		assert_eq!((layers[0], layers[2], layers[3]), (1.0, 1.0, 0.0));
		assert!((layers[1] - 21.4 / 41.88).abs() < 1e-9);
		let keys: Vec<&str> = find(&node, "kv")[0]["p"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.map(|i| i["k"][0]["t"].as_str().unwrap())
			.collect();
		assert_eq!(keys, ["From", "Digest", "Status", "Image"]);
	}

	#[test]
	fn compose_up_resources_and_service_logs() {
		let node =
			run("docker compose up", include_str!("../tests/fixtures/cloud/compose_up.txt"), 1);
		let items: Vec<(String, &str)> = find(&node, "item")
			.iter()
			.map(|i| (text_of(i["p"]["label"].as_array().unwrap()), i["p"]["tone"].as_str().unwrap()))
			.collect();
		assert_eq!(items, [
			("Network shop_default  Created".into(), "success"),
			("Container shop-db-1  Healthy".into(), "success"),
			("Container shop-web-1  Error".into(), "error")
		]);
		let logs = find(&node, "table")[0];
		assert_eq!(logs["p"]["rows"].as_array().unwrap().len(), 4);
		assert_eq!(text_of(cell_at(logs, 2, "Level")), "ERROR");
		assert_eq!(style_of(cell_at(logs, 0, "Service"), 0), "accent strong");
		assert_eq!(style_of(cell_at(logs, 1, "Service"), 0), "info strong");
		assert_eq!(text_of(cell_at(logs, 3, "Message")), "exited with code 1");
	}

	#[test]
	fn compose_logs_read_services_times_and_levels() {
		let node =
			run("docker compose logs", include_str!("../tests/fixtures/cloud/compose_logs.txt"), 0);
		let levels: Vec<String> = (0..4)
			.map(|r| text_of(cell_at(&node, r, "Level")))
			.collect();
		assert_eq!(levels, ["INFO", "INFO", "WARN", "ERROR"]);
		assert_eq!(text_of(cell_at(&node, 2, "Time")), "2026-09-30T00:12:05.410Z");
		assert_eq!(style_of(cell_at(&node, 2, "Time"), 0), "muted");
		assert_eq!(text_of(cell_at(&node, 2, "Message")), "slow query took 1840ms");
		assert_eq!(text_of(cell_at(&node, 0, "Service")), "db-1");
	}

	#[test]
	fn kubectl_logs_read_logfmt_json_klog_and_panics() {
		let node = run(
			"kubectl logs -f deploy/worker",
			include_str!("../tests/fixtures/cloud/kubectl_logs.txt"),
			0,
		);
		let levels: Vec<String> = (0..5)
			.map(|r| text_of(cell_at(&node, r, "Level")))
			.collect();
		assert_eq!(levels, ["INFO", "WARN", "ERROR", "INFO", "ERROR"]);
		assert_eq!(text_of(cell_at(&node, 2, "Message")), "redis dial failed");
		assert_eq!(text_of(cell_at(&node, 3, "Time")), "0930 00:10:03.000123");
		assert!(
			node["p"]["cols"]
				.as_array()
				.unwrap()
				.iter()
				.all(|c| c["head"] != "Service")
		);
	}

	#[test]
	fn cloud_json_lists_become_tables_and_objects_trees() {
		let node = run(
			"aws ec2 describe-instances",
			include_str!("../tests/fixtures/cloud/aws_ec2_instances.json"),
			0,
		);
		let table = find(&node, "table")[0];
		let heads: Vec<&str> = table["p"]["cols"]
			.as_array()
			.unwrap()
			.iter()
			.map(|c| c["head"].as_str().unwrap())
			.collect();
		assert_eq!(heads.len(), 6);
		assert!(!heads.contains(&"State") && !heads.contains(&"Tags"));
		assert_eq!(style_of(cell_at(table, 1, "EbsOptimized"), 0), "accent");
		assert_eq!(find(&node, "section")[0]["p"]["collapsed"], true);
		let buckets = run(
			"aws s3api list-buckets",
			include_str!("../tests/fixtures/cloud/aws_s3api_buckets.json"),
			0,
		);
		assert_eq!(text_of(buckets["c"][0]["p"]["spans"].as_array().unwrap()), "Buckets 2");
		assert_eq!(text_of(cell_at(find(&buckets, "table")[0], 1, "Name")), "acme-static");
		let project = run(
			"gcloud projects describe acme-prod --format=json",
			include_str!("../tests/fixtures/cloud/gcloud_describe.json"),
			0,
		);
		assert!(find(&project, "table").is_empty());
		assert_eq!(find(&project, "tree").len(), 1);
	}

	#[test]
	fn unreadable_output_has_no_view() {
		let run_view = |line: &str, output: &str| {
			let run = Invocation { line, typed: line, cwd: None };
			view(open(&Command::parse(&run).unwrap()).unwrap(), output, 0)
		};
		assert_eq!(run_view("kubectl get pods", "No resources found in default namespace.\n"), None);
		assert_eq!(
			run_view("aws ec2 describe-instances", "An error occurred (UnauthorizedOperation)\n"),
			None
		);
		assert_eq!(
			run_view("kubectl describe pod x", "Error from server (NotFound): pods \"x\" not found\n"),
			None
		);
	}

	#[test]
	fn recognizes_commands_and_declines_machine_formats() {
		for (line, id) in [
			("docker compose -f dev.yml ps", "docker.table"),
			("podman ps -a", "docker.table"),
			("docker image ls", "docker.table"),
			("docker volume ls", "docker.table"),
			("docker buildx build .", "docker.build"),
			("docker compose up --build", "docker.build"),
			("docker-compose logs -f web", "docker.logs"),
			("docker logs -f web-1", "docker.logs"),
			("kubectl -n kube-system get pods -o wide", "k8s.get"),
			("kubectl top pods", "k8s.get"),
			("kubectl get pods -ojson", "k8s.describe"),
			("kubectl describe node node-a", "k8s.describe"),
			("kubectl logs web-7d4b9c6f8d-2xkqp", "docker.logs"),
			("helm ls -A", "k8s.helm"),
			("tofu apply", "tf.plan"),
			("terraform -chdir=infra plan", "tf.plan"),
			("az vm list", "cloud.json"),
			("gcloud compute instances list --format json", "cloud.json"),
		] {
			assert_eq!(recognize(line).as_deref(), Some(id), "{line}");
		}
		for line in [
			"docker ps --format '{{.Names}}'",
			"docker ps -q",
			"docker stats",
			"docker run -it alpine",
			"kubectl get pods -o jsonpath='{.items[*].metadata.name}'",
			"kubectl get pods -o name",
			"kubectl get pods -o custom-columns=NAME:.metadata.name",
			"kubectl exec -it web -- sh",
			"k get pods",
			"helm list -o json",
			"terraform plan -json",
			"terraform init",
			"aws ec2 describe-instances --output table",
			"aws s3 ls",
			"gcloud compute instances list",
			"az vm list -o table",
		] {
			assert_eq!(recognize(line).as_deref(), None, "{line}");
		}
		assert_ne!(recognize("kubectl get pods --help").as_deref(), Some("k8s.get"));
	}
}
