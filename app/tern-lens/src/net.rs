//! Network tools: `ping` latency, HTTP clients (`curl`, `wget`, httpie, `xh`),
//! DNS lookups and route traces.

use std::{
	collections::VecDeque,
	net::{Ipv4Addr, Ipv6Addr},
};

use stencil_term::{Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family,
	build::{self, Align, Col, Item, MAX_ROWS, Node, NodeExt, Span, span},
	collect, collect_done,
	command::Command,
	parse,
};

/// A view function handed to [`collect`].
type View = fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>;

/// Latency samples the ping sparkline keeps.
const SPARK: usize = 120;
/// Width in cells of a hop's latency bar.
const BAR: usize = 12;
/// Partial blocks for a bar's last cell, by eighths.
const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
/// `curl` short options that take an argument: the rest of their word, or
/// the next argument, is that option's value.
const CURL_VALUED_SHORT: &str = "ACDEFHKPQTUXYbcdemortuwxyz";
/// `curl` long options that take an argument in the next word (unless `=` gives
/// it).
const CURL_VALUED_LONG: &[&str] = &[
	"abstract-unix-socket",
	"alt-svc",
	"aws-sigv4",
	"cacert",
	"capath",
	"cert",
	"cert-type",
	"ciphers",
	"config",
	"connect-timeout",
	"connect-to",
	"continue-at",
	"cookie",
	"cookie-jar",
	"create-file-mode",
	"crlfile",
	"curves",
	"data",
	"data-ascii",
	"data-binary",
	"data-raw",
	"data-urlencode",
	"delegation",
	"dns-interface",
	"dns-ipv4-addr",
	"dns-ipv6-addr",
	"dns-servers",
	"doh-url",
	"dump-header",
	"ech",
	"egd-file",
	"engine",
	"etag-compare",
	"etag-save",
	"expect100-timeout",
	"form",
	"form-string",
	"ftp-account",
	"ftp-alternative-to-user",
	"ftp-method",
	"ftp-port",
	"ftp-ssl-ccc-mode",
	"happy-eyeballs-timeout-ms",
	"haproxy-clientip",
	"header",
	"hostpubmd5",
	"hostpubsha256",
	"hsts",
	"interface",
	"ip-tos",
	"ipfs-gateway",
	"json",
	"keepalive-cnt",
	"keepalive-time",
	"key",
	"key-type",
	"knownhosts",
	"krb",
	"libcurl",
	"limit-rate",
	"local-port",
	"login-options",
	"mail-auth",
	"mail-from",
	"mail-rcpt",
	"max-filesize",
	"max-redirs",
	"max-time",
	"netrc-file",
	"noproxy",
	"oauth2-bearer",
	"output",
	"output-dir",
	"parallel-max",
	"parallel-max-host",
	"pass",
	"pinnedpubkey",
	"preproxy",
	"proto",
	"proto-default",
	"proto-redir",
	"proxy",
	"proxy-cacert",
	"proxy-capath",
	"proxy-cert",
	"proxy-cert-type",
	"proxy-ciphers",
	"proxy-crlfile",
	"proxy-header",
	"proxy-key",
	"proxy-key-type",
	"proxy-pass",
	"proxy-pinnedpubkey",
	"proxy-service-name",
	"proxy-tls13-ciphers",
	"proxy-tlsauthtype",
	"proxy-tlspassword",
	"proxy-tlsuser",
	"proxy-user",
	"proxy1.0",
	"pubkey",
	"quote",
	"random-file",
	"range",
	"rate",
	"referer",
	"request",
	"request-target",
	"resolve",
	"retry",
	"retry-delay",
	"retry-max-time",
	"sasl-authzid",
	"service-name",
	"sigalgs",
	"socks4",
	"socks4a",
	"socks5",
	"socks5-gssapi-service",
	"socks5-hostname",
	"speed-limit",
	"speed-time",
	"ssl-sessions",
	"stderr",
	"telnet-option",
	"tftp-blksize",
	"time-cond",
	"tls-max",
	"tls13-ciphers",
	"tlsauthtype",
	"tlspassword",
	"tlsuser",
	"trace",
	"trace-ascii",
	"trace-config",
	"unix-socket",
	"upload-file",
	"upload-flags",
	"url",
	"url-query",
	"user",
	"user-agent",
	"variable",
	"vlan-priority",
	"write-out",
];
/// httpie/xh options that leave the terminal (downloads, offline request dumps)
/// or print help.
const HTTPIE_DECLINE: &[&str] = &["-d", "--download", "--offline", "--help", "--version"];
/// `mtr` options that make a report instead of the interactive display.
const MTR_REPORT: &[&str] = &["-r", "--report", "-w", "--report-wide"];
/// `mtr` options that change the report's columns or format.
const MTR_DECLINE: &[&str] =
	&["-o", "--order", "-j", "--json", "-C", "--csv", "-x", "--xml", "-l", "--raw", "-p", "--split"];
/// DNS record types recognized as a `dig` query type argument.
const DNS_TYPES: &[&str] = &[
	"A", "AAAA", "CNAME", "MX", "NS", "TXT", "SOA", "PTR", "SRV", "CAA", "ANY", "DS", "DNSKEY",
	"HTTPS", "SVCB",
];
/// `host` phrases and the record type they report.
const HOST_KINDS: &[(&str, &str)] = &[
	(" has address ", "A"),
	(" has IPv6 address ", "AAAA"),
	(" is an alias for ", "CNAME"),
	(" mail is handled by ", "MX"),
	(" descriptive text ", "TXT"),
	(" name server ", "NS"),
	(" domain name pointer ", "PTR"),
	(" has SOA record ", "SOA"),
	(" has HTTP service bindings ", "HTTPS"),
];
/// `nslookup` `label = value` labels and the record type they report.
const NSLOOKUP_KINDS: &[(&str, &str)] = &[
	("canonical name", "CNAME"),
	("mail exchanger", "MX"),
	("text", "TXT"),
	("nameserver", "NS"),
	("name", "PTR"),
	("origin", "SOA"),
	("service", "SRV"),
];

/// Network tools.
pub const FAMILY: Family = Family {
	title_key: "families.network",
	lenses: &[
		Builtin {
			id:           "net.ping",
			name_key:     "builtins.net_ping_name",
			commands_key: "builtins.net_ping_commands",
		},
		Builtin {
			id:           "net.http",
			name_key:     "builtins.net_http_name",
			commands_key: "builtins.net_http_commands",
		},
		Builtin {
			id:           "net.dns",
			name_key:     "builtins.net_dns_name",
			commands_key: "builtins.net_dns_commands",
		},
		Builtin {
			id:           "net.trace",
			name_key:     "builtins.net_trace_name",
			commands_key: "builtins.net_trace_commands",
		},
	],
	open,
};

/// A lens for the network commands this family reads.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let view: View = match cmd.program.as_str() {
		"ping" | "ping6" => {
			return (!cmd.flag(&["-f", "--help"])).then(|| Box::new(Ping::default()) as Box<dyn Lens>);
		},
		"curl" => curl(cmd)?,
		"http" | "https" | "xh" | "xhs" => httpie(cmd)?,
		"wget" => {
			if cmd.flag(&["--help", "--version", "-h", "-V"])
				|| cmd.value(&["-O", "--output-document"]) == Some("-")
			{
				return None;
			}
			wget
		},
		"dig" if cmd.args.iter().any(|a| a == "+short") => dig_short,
		"dig" => dig,
		"host" if has_operand(cmd) => host,
		"nslookup" if has_operand(cmd) => nslookup,
		"traceroute" | "traceroute6" if has_operand(cmd) => traceroute,
		"mtr" if cmd.flag(MTR_REPORT) && !cmd.flag(MTR_DECLINE) => mtr,
		_ => return None,
	};
	let id = match cmd.program.as_str() {
		"dig" | "host" | "nslookup" => "net.dns",
		"traceroute" | "traceroute6" | "mtr" => "net.trace",
		_ => "net.http",
	};
	let live = id == "net.http" || matches!(cmd.program.as_str(), "traceroute" | "traceroute6");
	Some(if live {
		collect(id, view, Ctx::of(cmd))
	} else {
		collect_done(id, view, Ctx::of(cmd))
	})
}

/// Whether the command has an argument that isn't an option (a host to look
/// up); without one these tools go interactive or print usage.
fn has_operand(cmd: &Command<'_>) -> bool {
	cmd.args.iter().any(|a| !a.starts_with('-'))
}

/// What an option's `--no-` or `--expand-` prefix changes.
#[derive(Clone, Copy)]
enum Prefix {
	Plain,
	No,
	Expand,
}

/// One URL/output binding slot of curl's `getout` list: URLs and outputs pair
/// up independently, each filling its next unfilled slot.
#[derive(Default)]
struct Getout {
	url_set: bool,
	out_set: bool,
	to_file: bool,
}

/// One curl operation, with its own output switches and `getout` list.
#[derive(Default)]
struct Operation {
	headers:         bool,
	dump_stdout:     bool,
	remote_name_all: bool,
	config:          bool,
	url_get:         usize,
	url_out:         usize,
	nodes:           Vec<Getout>,
}

impl Operation {
	/// A new `getout` node starts with the current remote-name default.
	fn new_node(&self) -> Getout {
		Getout { to_file: self.remote_name_all, ..Getout::default() }
	}

	/// Next `getout` node whose URL isn't set yet, appending one if needed.
	fn add_url(&mut self) {
		while self.url_get < self.nodes.len() && self.nodes[self.url_get].url_set {
			self.url_get += 1;
		}
		if self.url_get == self.nodes.len() {
			let node = self.new_node();
			self.nodes.push(node);
		}
		self.nodes[self.url_get].url_set = true;
	}

	/// Next `getout` node without an output set yet, appending one if needed.
	fn next_out_node(&mut self) -> &mut Getout {
		while self.url_out < self.nodes.len() && self.nodes[self.url_out].out_set {
			self.url_out += 1;
		}
		if self.url_out == self.nodes.len() {
			let node = self.new_node();
			self.nodes.push(node);
		}
		&mut self.nodes[self.url_out]
	}
}

/// What a `curl` command line does with its output, read by skipping option
/// values and splitting bundles the way `curl` itself does.
#[derive(Default)]
struct CurlOpts {
	decline:    bool,
	verbose:    bool,
	operations: Vec<Operation>,
}

impl CurlOpts {
	fn read(args: &[String]) -> Self {
		let mut opts = Self { operations: vec![Operation::default()], ..Self::default() };
		let mut stillflags = true;
		let mut i = 0;
		while let Some(arg) = args.get(i).map(String::as_str) {
			if stillflags && arg == "--" {
				stillflags = false;
			} else if stillflags && let Some(word) = arg.strip_prefix("--") {
				let (word, prefix) = if let Some(rest) = word.strip_prefix("no-") {
					(rest, Prefix::No)
				} else if let Some(rest) = word.strip_prefix("expand-") {
					(rest, Prefix::Expand)
				} else {
					(word, Prefix::Plain)
				};
				let (name, inline) = match word.split_once('=') {
					Some((name, value)) => (name, Some(value)),
					None => (word, None),
				};
				let valued = CURL_VALUED_LONG.contains(&name);
				if matches!(prefix, Prefix::No) && valued {
					opts.decline = true;
				} else if valued {
					let val = if let Some(v) = inline {
						Some(v)
					} else {
						i += 1;
						args.get(i).map(String::as_str)
					};
					if val.is_none() {
						opts.decline = true;
					}
					opts.long(name, val, prefix);
				} else {
					opts.long(name, None, prefix);
				}
			} else if stillflags && arg.starts_with('-') && arg.len() > 1 {
				let mut rest = &arg[1..];
				while let Some(c) = rest.chars().next() {
					rest = &rest[c.len_utf8()..];
					// `:` is short `--next`; curl ignores the rest of this word.
					if c == ':' {
						opts.next_operation();
						break;
					}
					if CURL_VALUED_SHORT.contains(c) {
						let val = if rest.is_empty() {
							i += 1;
							args.get(i).map(String::as_str)
						} else {
							Some(rest)
						};
						opts.short(c, val);
						break;
					}
					opts.short(c, None);
				}
			} else {
				opts.current().add_url();
			}
			i += 1;
		}
		for op in &mut opts.operations {
			if op.config && !op.nodes.iter().any(|node| node.url_set) {
				op.add_url();
			}
		}
		opts
	}

	fn current(&mut self) -> &mut Operation {
		self.operations.last_mut().expect("curl has one operation")
	}

	fn next_operation(&mut self) {
		self.operations.push(Operation::default());
	}

	fn parse_output(&mut self, val: Option<&str>) {
		let Some(val) = val else {
			self.decline = true;
			return;
		};
		let node = self.current().next_out_node();
		node.out_set = true;
		node.to_file = val != "-";
	}

	fn parse_remote_name(&mut self, toggle: bool) {
		if !toggle && !self.current().remote_name_all {
			return;
		}
		let node = self.current().next_out_node();
		node.out_set = true;
		node.to_file = toggle;
	}

	fn short(&mut self, c: char, val: Option<&str>) {
		match c {
			'w' | 'h' | 'V' | 'M' => self.decline = true,
			'v' => self.verbose = true,
			'o' => self.parse_output(val),
			'O' => self.parse_remote_name(true),
			'i' | 'I' => self.current().headers = true,
			'D' => self.current().dump_stdout = val == Some("-"),
			'K' => {
				self.current().config = true;
				if val.is_none() {
					self.decline = true;
				}
			},
			_ => {},
		}
	}

	fn long(&mut self, name: &str, val: Option<&str>, prefix: Prefix) {
		let toggle = !matches!(prefix, Prefix::No);
		let expand = matches!(prefix, Prefix::Expand);
		match name {
			"write-out" | "trace" | "trace-ascii" | "help" | "version" => self.decline = true,
			"manual" if toggle => self.decline = true,
			"verbose" => self.verbose = toggle,
			"output" => {
				if expand && val.is_some_and(|v| v.contains("{{")) {
					self.decline = true;
				}
				self.parse_output(val);
			},
			"url" => self.current().add_url(),
			"remote-name" => self.parse_remote_name(toggle),
			"remote-name-all" => self.current().remote_name_all = toggle,
			"include" | "head" | "show-headers" => self.current().headers = toggle,
			"dump-header" => self.current().dump_stdout = val == Some("-"),
			"config" => self.current().config = true,
			"next" if toggle => self.next_operation(),
			_ => {},
		}
	}
}

/// The view for a `curl` invocation, or `None` when its output isn't a
/// transfer.
fn curl(cmd: &Command<'_>) -> Option<View> {
	let opts = CurlOpts::read(&cmd.args);
	if opts.decline {
		return None;
	}
	if !opts
		.operations
		.iter()
		.any(|op| op.nodes.iter().any(|node| node.url_set))
	{
		return None;
	}
	let any_dump_stdout = opts.operations.iter().any(|op| op.dump_stdout);
	let all_files = opts
		.operations
		.iter()
		.flat_map(|op| &op.nodes)
		.filter(|node| node.url_set)
		.all(|node| node.to_file);
	let any_headers = opts
		.operations
		.iter()
		.any(|op| op.headers && op.nodes.iter().any(|node| node.url_set && !node.to_file));
	if opts.verbose {
		Some(curl_verbose)
	} else if any_dump_stdout {
		Some(http_include)
	} else if all_files {
		Some(curl_download)
	} else if any_headers {
		Some(http_include)
	} else {
		Some(http_body)
	}
}

/// The view for an httpie/xh invocation: headers and body unless it prints the
/// body only.
fn httpie(cmd: &Command<'_>) -> Option<View> {
	if cmd.flag(HTTPIE_DECLINE) || !has_operand(cmd) {
		return None;
	}
	let body_only = cmd.flag(&["-b", "--body"])
		|| cmd
			.value(&["-p", "--print"])
			.is_some_and(|p| !p.contains('h'));
	Some(if body_only { http_body } else { http_include })
}

/// Plain text of every line.
fn texts(lines: &[OutputLine]) -> Vec<&str> {
	lines.iter().map(|l| l.text.as_str()).collect()
}

/// First whitespace-separated word of `s` and the rest, trimmed.
fn word(s: &str) -> Option<(&str, &str)> {
	let s = s.trim_start();
	if s.is_empty() {
		return None;
	}
	let end = s.find(char::is_whitespace).unwrap_or(s.len());
	Some((&s[..end], s[end..].trim_start()))
}

/// The text following the first `key` in `s`.
fn after<'a>(s: &'a str, key: &str) -> Option<&'a str> {
	s.find(key).map(|i| &s[i + key.len()..])
}

/// The decimal number `s` starts with.
fn number(s: &str) -> Option<f64> {
	let end = s
		.find(|c: char| !(c.is_ascii_digit() || c == '.'))
		.unwrap_or(s.len());
	s[..end].parse().ok()
}

/// A latency in milliseconds with precision that suits its size.
fn ms(v: f64) -> String {
	if v < 1.0 {
		format!("{v:.3} ms")
	} else if v < 10.0 {
		format!("{v:.2} ms")
	} else if v < 100.0 {
		format!("{v:.1} ms")
	} else {
		format!("{v:.0} ms")
	}
}

/// A percentage without a needless `.0`.
fn percent(v: f64) -> String {
	if v.fract() == 0.0 {
		format!("{v:.0}%")
	} else {
		format!("{v:.1}%")
	}
}

/// Tone of a packet-loss percentage.
fn loss_tone(pct: f64) -> &'static str {
	if pct <= 0.0 {
		"success"
	} else if pct >= 100.0 {
		"error"
	} else {
		"warning"
	}
}

/// A kv label.
fn label(t: impl Into<String>) -> Vec<Span> {
	vec![span(t, "")]
}

/// One ping probe's outcome.
#[derive(Clone, Copy)]
enum Probe {
	/// Answered after this RTT (ms).
	Reply(f64),
	/// Lost (timeout, unreachable).
	Lost,
}

/// Ping's reading of its output, kept incrementally so a long run stays cheap.
#[derive(Default)]
struct Ping {
	/// Target as named on the command line.
	host:    Option<String>,
	/// Resolved address.
	ip:      Option<String>,
	/// The last `SPARK` samples as (label, ms); a lost probe is 0.
	samples: VecDeque<(String, f64)>,
	/// Latest probe.
	current: Option<Probe>,
	/// Replies seen.
	replies: u32,
	/// Probes reported lost (timeouts, unreachable).
	lost:    u32,
	/// Smallest RTT seen.
	min:     Option<f64>,
	/// Largest RTT seen.
	max:     Option<f64>,
	/// Sum of RTTs, for the running average.
	sum:     f64,
	/// Final `transmitted, received, loss` line.
	summary: Option<(u32, u32, f64)>,
	/// Final `min/avg/max/stddev` line.
	rtt:     Option<[f64; 4]>,
	/// The command has exited.
	done:    bool,
	/// Monotonic revision bumped on every line or finish.
	rev:     u64,
	/// Revision `cached` was built from.
	viewed:  Option<u64>,
	/// Cached view from `viewed`.
	cached:  Option<Node>,
}

impl Ping {
	/// Reads one line of ping output.
	fn read(&mut self, line: &str) {
		if let Some(rest) = line.strip_prefix("PING6(") {
			self.host = rest.split("--> ").nth(1).map(|h| h.trim().to_owned());
		} else if let Some(rest) = line.strip_prefix("PING ") {
			if let Some((host, tail)) = rest.split_once('(') {
				self.host = Some(host.trim().to_owned());
				self.ip = tail.split_once(')').map(|(ip, _)| ip.to_owned());
			}
		} else if line.contains("packets transmitted") {
			self.summary = summary(line);
		} else if line.starts_with("round-trip ") || line.starts_with("rtt ") {
			self.rtt = rtt(line);
		} else if let Some(t) = after(line, "time=")
			.or_else(|| after(line, "time<"))
			.and_then(number)
		{
			self.sample(seq(line), Some(t));
		} else if line.starts_with("Request timeout for icmp_seq")
			|| line.starts_with("no answer yet for icmp_seq")
			|| line.contains("Unreachable")
			|| line.contains("Time to live exceeded")
		{
			self.sample(seq(line), None);
		}
	}

	/// Records a probe: its RTT, or `None` when lost.
	fn sample(&mut self, seq: Option<u64>, rtt: Option<f64>) {
		let seq = seq.map_or_default(|s| format!("#{s} "));
		let entry = if let Some(t) = rtt {
			self.replies += 1;
			self.sum += t;
			self.min = Some(self.min.map_or(t, |m| m.min(t)));
			self.max = Some(self.max.map_or(t, |m| m.max(t)));
			(format!("{seq}{}", ms(t)), t)
		} else {
			self.lost += 1;
			(stencil_i18n::tr!("net.lost", seq = seq), 0.0)
		};
		if self.samples.len() == SPARK {
			self.samples.pop_front();
		}
		self.samples.push_back(entry);
		self.current = Some(rtt.map_or(Probe::Lost, Probe::Reply));
	}
}

/// The `icmp_seq` of a reply or timeout line.
fn seq(line: &str) -> Option<u64> {
	let s = after(line, "icmp_seq=").or_else(|| after(line, "icmp_seq "))?;
	let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
	s[..end].parse().ok()
}

/// `N packets transmitted, M [packets ]received, [+E errors, ]X% packet loss[,
/// time T]`.
fn summary(line: &str) -> Option<(u32, u32, f64)> {
	let (mut sent, mut received, mut loss) = (None, None, None);
	for part in line.split(',').map(str::trim) {
		let Some((first, _)) = word(part) else {
			continue;
		};
		if part.ends_with("transmitted") {
			sent = first.parse().ok();
		} else if part.ends_with("received") {
			received = first.parse().ok();
		} else if part.ends_with("packet loss") {
			loss = first.trim_end_matches('%').parse().ok();
		}
	}
	Some((sent?, received?, loss?))
}

/// `round-trip min/avg/max/stddev = a/b/c/d ms` (macOS) or `rtt
/// min/avg/max/mdev = …` (Linux).
fn rtt(line: &str) -> Option<[f64; 4]> {
	let (_, values) = line.split_once(" = ")?;
	let mut it = values.split('/').map(str::trim).map(number);
	Some([it.next()??, it.next()??, it.next()??, it.next()??])
}

impl Lens for Ping {
	fn id(&self) -> &'static str {
		"net.ping"
	}

	fn dirty(&self) -> bool {
		self.viewed != Some(self.rev)
	}

	fn line(&mut self, line: &OutputLine) {
		self.read(&line.text);
		self.rev += 1;
	}

	fn finish(&mut self, _status: i32) {
		self.done = true;
		self.rev += 1;
	}

	fn view(&mut self) -> Option<Node> {
		if self.viewed == Some(self.rev) {
			return self.cached.clone();
		}
		let _span = tracing::trace_span!("lens_parse", lens = self.id()).entered();
		let Some(host) = self.host.as_deref() else {
			self.viewed = Some(self.rev);
			self.cached = None;
			if self.done {
				tracing::debug!(lens = self.id(), "lens fell back");
			}
			return None;
		};
		let mut head = vec![(label(stencil_i18n::tr!("net.host")), vec![span(host, "strong")])];
		if let Some(ip) = self.ip.as_deref().filter(|ip| *ip != host) {
			head.push((label(stencil_i18n::tr!("net.address")), vec![span(ip, "code")]));
		}
		let mut c = vec![build::kv(head)];
		if !self.samples.is_empty() {
			c.push(build::spark(self.samples.iter().cloned().collect()));
		}
		let mut stats = Vec::new();
		if !self.done
			&& let Some(current) = self.current
		{
			let value = match current {
				Probe::Reply(t) => span(ms(t), "num"),
				Probe::Lost => span(stencil_i18n::tr!("net.timeout"), "warning"),
			};
			stats.push((label(stencil_i18n::tr!("net.current")), vec![value]));
		}
		let avg = (self.replies > 0).then(|| self.sum / f64::from(self.replies));
		let (min, avg, max, dev) = match self.rtt {
			Some([min, avg, max, dev]) => (Some(min), Some(avg), Some(max), Some(dev)),
			None => (self.min, avg, self.max, None),
		};
		for (name, value) in [
			(stencil_i18n::tr!("net.min"), min),
			(stencil_i18n::tr!("net.avg"), avg),
			(stencil_i18n::tr!("net.max"), max),
			(stencil_i18n::tr!("net.stddev"), dev),
		] {
			if let Some(v) = value {
				stats.push((label(name), vec![span(ms(v), "num")]));
			}
		}
		let sent = self.replies + self.lost;
		let (sent, received, loss) = self.summary.unwrap_or_else(|| {
			let loss = if sent == 0 {
				0.0
			} else {
				f64::from(self.lost) * 100.0 / f64::from(sent)
			};
			(sent, self.replies, loss)
		});
		if sent > 0 {
			stats.push((label(stencil_i18n::tr!("net.received")), vec![span(
				stencil_i18n::tr!("net.of_2", received = received, sent = sent),
				"num",
			)]));
			stats.push((label(stencil_i18n::tr!("net.loss")), vec![span(
				percent(loss),
				loss_tone(loss),
			)]));
		}
		if !stats.is_empty() {
			c.push(build::kv(stats));
		}
		let view = Some(build::col(c));
		self.viewed = Some(self.rev);
		self.cached.clone_from(&view);
		view
	}
}

/// One HTTP response as printed: status line, headers, body lines.
struct Response<'a> {
	/// Protocol version after `HTTP/`.
	version: &'a str,
	/// Status code.
	code:    u16,
	/// Reason phrase (empty on HTTP/2).
	reason:  &'a str,
	/// Header name/value pairs in order.
	headers: Vec<(&'a str, &'a str)>,
	/// Body lines.
	body:    Vec<&'a str>,
}

/// `HTTP/<version> <code> [reason]`.
fn status_line(s: &str) -> Option<(&str, u16, &str)> {
	let mut it = s.strip_prefix("HTTP/")?.splitn(3, ' ');
	let version = it.next()?;
	let code = it
		.next()
		.filter(|c| c.len() == 3)?
		.parse()
		.ok()
		.filter(|c| (100..600).contains(c))?;
	Some((version, code, it.next().unwrap_or("").trim()))
}

/// `Name: value` with a token name.
fn header_line(s: &str) -> Option<(&str, &str)> {
	let (k, v) = s.split_once(':')?;
	(!k.is_empty()
		&& k
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
	.then(|| (k, v.trim()))
}

/// Lines before the first status line, and every response after it.
fn responses<'a>(lines: &[&'a str]) -> (Vec<&'a str>, Vec<Response<'a>>) {
	let (mut pre, mut out) = (Vec::new(), Vec::<Response<'a>>::new());
	let mut in_head = false;
	for &line in lines {
		if let Some((version, code, reason)) = status_line(line) {
			out.push(Response { version, code, reason, headers: Vec::new(), body: Vec::new() });
			in_head = true;
			continue;
		}
		match out.last_mut() {
			None => pre.push(line),
			Some(r) if in_head => {
				if let Some(h) = header_line(line) {
					r.headers.push(h);
				} else {
					in_head = false;
					if !line.is_empty() {
						r.body.push(line);
					}
				}
			},
			Some(r) => r.body.push(line),
		}
	}
	(pre, out)
}

/// Tone of an HTTP status class.
const fn status_tone(code: u16) -> &'static str {
	match code {
		200..300 => "success",
		300..400 => "info",
		400..500 => "warning",
		500.. => "error",
		_ => "neutral",
	}
}

/// `200 OK` (or just `200`) as a badge toned by class.
fn status_badge(code: u16, reason: &str) -> Node {
	let t = if reason.is_empty() {
		code.to_string()
	} else {
		format!("{code} {reason}")
	};
	build::badge(t, status_tone(code))
}

/// Headers as kv with names in the `info` style (`key` draws keycaps).
fn headers_node(headers: &[(&str, &str)]) -> Node {
	build::kv(
		headers
			.iter()
			.map(|(k, v)| (vec![span(*k, "info")], vec![span(*v, "")]))
			.collect(),
	)
}

/// Headers as a section headed by `title` and their count.
fn headers_section(title: impl Into<String>, headers: &[(&str, &str)]) -> Node {
	build::section(vec![span(title, "strong"), span(format!(" {}", headers.len()), "muted")], vec![
		headers_node(headers),
	])
}

/// The `Content-Type` header's value.
fn content_type<'a>(headers: &[(&str, &'a str)]) -> Option<&'a str> {
	headers
		.iter()
		.find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
		.map(|(_, v)| *v)
}

/// A response body: JSON as a tree, anything else as code in the language its
/// type or first line suggests.
fn body_node(lines: &[&str], ctype: Option<&str>) -> Option<Node> {
	let start = lines.iter().position(|l| !l.trim().is_empty())?;
	let end = lines.iter().rposition(|l| !l.trim().is_empty())? + 1;
	let lines = &lines[start..end];
	let ct = ctype.unwrap_or("").to_ascii_lowercase();
	let shown = &lines[..lines.len().min(MAX_ROWS)];
	let text = shown.join("\n");
	if !ct.contains("html")
		&& !ct.contains("xml")
		&& shown.len() == lines.len()
		&& let Some(tree) = parse::json_tree(&text)
	{
		return Some(tree);
	}
	let code = build::code(text, Some(body_lang(&ct, lines[0])), None);
	Some(if shown.len() < lines.len() {
		build::col(vec![code, build::overflow(lines.len() - shown.len())])
	} else {
		code
	})
}

/// Highlighting language for a body from its content type or first line.
fn body_lang(ct: &str, first: &str) -> &'static str {
	let head = first.trim_start().to_ascii_lowercase();
	if ct.contains("html") || head.starts_with("<!doctype html") || head.starts_with("<html") {
		"html"
	} else if ct.contains("xml") || head.starts_with("<?xml") {
		"xml"
	} else if ct.contains("json") {
		"json"
	} else {
		"text"
	}
}

/// A body printed on its own (`curl URL`, `http -b`).
fn http_body(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	if texts
		.iter()
		.all(|l| l.trim().is_empty() || l.starts_with("curl: ("))
	{
		return None;
	}
	body_node(&texts, None)
}

/// Status, headers and body (`curl -i`, `curl -I`, httpie, xh); earlier
/// responses (redirects, `100 Continue`) collapsed.
fn http_include(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let (pre, resps) = responses(&texts);
	let (last, earlier) = resps.split_last()?;
	let mut c = Vec::new();
	let mut pre = pre.into_iter().filter(|l| !l.trim().is_empty());
	match pre.next() {
		Some(first)
			if first
				.split_whitespace()
				.last()
				.is_some_and(|w| w.starts_with("HTTP/")) =>
		{
			let headers: Vec<_> = pre.filter_map(header_line).collect();
			c.push(
				build::section(
					vec![span(stencil_i18n::tr!("net.request"), "strong"), span(first, "code")],
					vec![headers_node(&headers)],
				)
				.collapsed(true),
			);
		},
		Some(first) => {
			c.push(build::lines(
				std::iter::once(first)
					.chain(pre)
					.map(|l| build::text(vec![span(l, "warning")]))
					.collect(),
			));
		},
		None => {},
	}
	for r in earlier {
		let head = vec![
			span(format!("HTTP/{} ", r.version), "muted"),
			span(format!("{} {}", r.code, r.reason).trim_end(), status_tone(r.code)),
		];
		c.push(build::section(head, vec![headers_node(&r.headers)]).collapsed(true));
	}
	c.push(build::row(vec![
		status_badge(last.code, last.reason),
		build::text(vec![span(format!("HTTP/{}", last.version), "muted")]),
	]));
	if !last.headers.is_empty() {
		c.push(headers_section(stencil_i18n::tr!("net.headers"), &last.headers));
	}
	c.extend(body_node(&last.body, content_type(&last.headers)));
	Some(build::col(c))
}

/// `curl -v`: connection info, request and response headers as sections, then
/// the body.
fn curl_verbose(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let (mut info, mut request, mut response, mut body) =
		(Vec::new(), Vec::<&str>::new(), Vec::new(), Vec::new());
	let mut status = None;
	let mut prev = ' ';
	for line in texts(lines) {
		let marker = line.chars().next().unwrap_or(' ');
		let rest = line.get(2..).unwrap_or("");
		match marker {
			'*' if line.len() == 1 || line.as_bytes()[1] == b' ' => info.push(rest.trim_start()),
			'>' if line.len() == 1 || line.as_bytes()[1] == b' ' => {
				if prev != '>' {
					request.clear();
				}
				if !rest.is_empty() {
					request.push(rest);
				}
			},
			'<' if line.len() == 1 || line.as_bytes()[1] == b' ' => {
				if let Some(s) = status_line(rest) {
					status = Some(s);
					response.clear();
				} else if let Some(h) = header_line(rest) {
					response.push(h);
				}
			},
			'{' | '}' if rest.starts_with('[') => {},
			_ => body.push(line),
		}
		prev = marker;
	}
	if info.is_empty() && status.is_none() {
		return None;
	}
	let mut c = Vec::new();
	if !info.is_empty() {
		let shown = info.len().min(MAX_ROWS);
		let mut rows: Vec<Node> = info[..shown]
			.iter()
			.map(|l| build::text(vec![span(*l, "muted")]))
			.collect();
		if shown < info.len() {
			rows.push(build::overflow(info.len() - shown));
		}
		c.push(
			build::section(
				vec![
					span(stencil_i18n::tr!("net.connection"), "strong"),
					span(format!(" {}", info.len()), "muted"),
				],
				rows,
			)
			.collapsed(true),
		);
	}
	if let Some((first, rest)) = request.split_first() {
		let headers: Vec<_> = rest.iter().copied().filter_map(header_line).collect();
		c.push(
			build::section(
				vec![span(stencil_i18n::tr!("net.request"), "strong"), span(*first, "code")],
				vec![headers_node(&headers)],
			)
			.collapsed(true),
		);
	}
	if let Some((version, code, reason)) = status {
		let head = vec![
			span(stencil_i18n::tr!("net.response"), "strong"),
			span(stencil_i18n::tr!("net.http", version = version), "muted"),
		];
		c.push(build::section(head, vec![status_badge(code, reason), headers_node(&response)]));
	}
	c.extend(body_node(&body, content_type(&response)));
	Some(build::col(c))
}

/// `curl -o`/`-O`: the progress meter's final row per transfer as progress and
/// kv, errors as text.
fn curl_download(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut transfers: Vec<Option<Vec<&str>>> = Vec::new();
	let (mut bar, mut errors) = (None, Vec::new());
	for line in texts(lines) {
		let t = line.trim_start();
		if t.starts_with("% Total") {
			transfers.push(None);
		} else if let Some(e) = t.strip_prefix("curl: ") {
			errors.push(e);
		} else if t.starts_with('#') {
			bar = t
				.split_whitespace()
				.last()
				.and_then(|p| p.strip_suffix('%'))
				.and_then(|p| p.parse::<f64>().ok());
		} else {
			let f: Vec<&str> = t.split_whitespace().collect();
			if f.len() == 12 && f[0].parse::<u8>().is_ok() {
				match transfers.last_mut() {
					Some(slot) => *slot = Some(f),
					None => transfers.push(Some(f)),
				}
			}
		}
	}
	let mut c = Vec::new();
	for f in transfers.into_iter().flatten() {
		let pct = f[0].parse::<f64>().unwrap_or(0.0) / 100.0;
		let known = f[1] != "0" || pct > 0.0;
		c.push(build::progress(known.then_some(pct), vec![
			span(f[3], "num"),
			span(stencil_i18n::tr!("net.of"), "muted"),
			span(f[1], "num"),
		]));
		c.push(build::kv(vec![
			(label(stencil_i18n::tr!("net.received")), vec![span(f[3], "num")]),
			(label(stencil_i18n::tr!("net.average_speed")), vec![span(format!("{}/s", f[6]), "num")]),
			(label(stencil_i18n::tr!("net.time")), vec![span(f[9], "num")]),
		]));
	}
	if let Some(p) = bar {
		c.push(build::progress(Some(p / 100.0), vec![span(percent(p), "num")]));
	}
	if !errors.is_empty() {
		c.push(build::lines(
			errors
				.into_iter()
				.map(|e| build::text(vec![span(e, "error")]))
				.collect(),
		));
	}
	(!c.is_empty()).then(|| build::col(c))
}

/// One `wget` download as its log reports it.
#[derive(Default)]
struct Download<'a> {
	/// Requested URL.
	url:    &'a str,
	/// Final response status.
	status: Option<(u16, &'a str)>,
	/// `Length:` in human units, or `unspecified`.
	length: Option<&'a str>,
	/// Content type from `Length: … [type]`.
	kind:   Option<&'a str>,
	/// `Saving to:` file.
	file:   Option<&'a str>,
	/// Progress fraction, when the length is known.
	pct:    Option<f64>,
	/// Downloaded size from the progress bar.
	size:   Option<&'a str>,
	/// Speed from the progress bar or the final line.
	speed:  Option<&'a str>,
	/// Duration from `in 1.4s`.
	took:   Option<&'a str>,
	/// Bytes from `saved [N/M]`.
	saved:  Option<&'a str>,
	/// Error lines.
	errors: Vec<&'a str>,
}

/// Text between the first `open` and the following `close`.
fn between(s: &str, open: char, close: char) -> Option<&str> {
	let (_, rest) = s.split_once(open)?;
	Some(rest.split_once(close)?.0)
}

/// `wget` downloads: status badge, progress and a kv of file, type, size, speed
/// and time.
fn wget(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut downloads: Vec<Download<'_>> = Vec::new();
	for line in texts(lines) {
		if line.starts_with("--")
			&& let Some((_, url)) = line.split_once("--  ")
		{
			downloads.push(Download { url: url.trim(), ..Download::default() });
			continue;
		}
		let Some(d) = downloads.last_mut() else {
			continue;
		};
		if let Some(rest) = after(line, "request sent, awaiting response... ") {
			let (code, reason) = word(rest).unwrap_or((rest, ""));
			d.status = code.parse().ok().map(|c| (c, reason));
		} else if let Some(rest) = line.strip_prefix("Length: ") {
			d.length = between(rest, '(', ')').or_else(|| word(rest).map(|(w, _)| w));
			d.kind = between(rest, '[', ']');
		} else if let Some(rest) = line.strip_prefix("Saving to: ") {
			d.file = Some(rest.trim_matches(|c: char| matches!(c, '‘' | '’' | '\'' | '"' | '`')));
		} else if line.contains(" saved [") {
			d.speed = between(line, '(', ')');
			d.saved = line
				.rsplit_once('[')
				.and_then(|(_, s)| s.split(['/', ']']).next());
			d.pct = Some(1.0);
		} else if let Some((before, rest)) = line.split_once('[')
			&& let Some((bar, tail)) = rest.split_once(']')
			&& bar.chars().all(|c| matches!(c, '=' | '<' | '>' | ' '))
		{
			d.pct = before
				.strip_suffix('%')
				.and_then(|b| b.split_whitespace().last())
				.and_then(|p| p.parse::<f64>().ok())
				.map(|p| p / 100.0)
				.or(d.pct);
			let mut words = tail.split_whitespace();
			d.size = words.next().or(d.size);
			d.speed = words.next().or(d.speed);
			if words.next() == Some("in") {
				d.took = words.next();
			}
		} else if line.starts_with("ERROR") || line.contains("failed:") {
			d.errors.push(line);
		}
	}
	if downloads.is_empty() {
		return None;
	}
	let mut c = Vec::new();
	for d in &downloads {
		let mut head = Vec::new();
		if let Some((code, reason)) = d.status {
			head.push(status_badge(code, reason));
		}
		head.push(build::text(vec![build::link(d.url, d.url, "link")]));
		c.push(build::row(head));
		if d.pct.is_some() || d.size.is_some() {
			let size = d.saved.or(d.size).unwrap_or("");
			c.push(build::progress(d.pct, vec![
				span(size, "num"),
				span(format!(" {}", d.speed.unwrap_or("")).trim_end(), "muted"),
			]));
		}
		let items: Vec<_> = [
			(stencil_i18n::tr!("net.file"), d.file, true),
			(stencil_i18n::tr!("net.type"), d.kind, false),
			(stencil_i18n::tr!("net.length"), d.length, false),
			(stencil_i18n::tr!("net.speed"), d.speed, false),
			(stencil_i18n::tr!("net.time"), d.took, false),
		]
		.into_iter()
		.filter_map(|(k, v, path)| Some((label(k), vec![span(v?, if path { "path" } else { "" })])))
		.collect();
		if !items.is_empty() {
			c.push(build::kv(items));
		}
		if !d.errors.is_empty() {
			c.push(build::lines(
				d.errors
					.iter()
					.map(|e| build::text(vec![span(*e, "error")]))
					.collect(),
			));
		}
	}
	Some(build::col(c))
}

/// A DNS resource record.
struct Record<'a> {
	/// Owner name.
	name:  &'a str,
	/// TTL in seconds, when printed.
	ttl:   Option<&'a str>,
	/// Record type (`A`, `MX`, …).
	kind:  &'a str,
	/// Record data.
	value: &'a str,
}

/// Whether `w` looks like a record type mnemonic.
fn is_type(w: &str) -> bool {
	w.len() <= 10
		&& w.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
		&& w
			.bytes()
			.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// A zone-file style record: `name [ttl] [class] type data`.
fn record(line: &str) -> Option<Record<'_>> {
	let (name, rest) = word(line)?;
	let (mut w, mut rest) = word(rest)?;
	let mut ttl = None;
	if w.bytes().all(|b| b.is_ascii_digit()) {
		ttl = Some(w);
		(w, rest) = word(rest)?;
	}
	if matches!(w, "IN" | "CH" | "HS" | "ANY") {
		(w, rest) = word(rest)?;
	}
	is_type(w).then_some(Record { name, ttl, kind: w, value: rest })
}

/// Span style for a record type, standing in for a badge inside table cells.
fn type_style(kind: &str) -> &'static str {
	match kind {
		"A" | "AAAA" => "info",
		"CNAME" | "DNAME" | "PTR" => "accent",
		"MX" => "warning",
		"NS" => "success",
		"TXT" | "SPF" => "code",
		"SOA" => "muted",
		_ => "strong",
	}
}

/// Tone of a DNS response code.
fn rcode_tone(rcode: &str) -> &'static str {
	match rcode {
		"NOERROR" => "success",
		"NXDOMAIN" | "SERVFAIL" | "REFUSED" => "error",
		_ => "warning",
	}
}

/// Records as a table; the TTL column only when `ttl`.
fn records_table(recs: &[Record<'_>], ttl: bool) -> Node {
	let mut cols = vec![Col { grow: 1.0, ..Col::new("name", stencil_i18n::tr!("net.name")) }];
	if ttl {
		cols.push(Col {
			align: Align::End,
			priority: -1,
			..Col::new("ttl", stencil_i18n::tr!("net.ttl"))
		});
	}
	cols.push(Col::new("type", stencil_i18n::tr!("net.type")));
	cols.push(Col { grow: 2.0, ..Col::new("value", stencil_i18n::tr!("net.value")) });
	let rows = recs
		.iter()
		.take(MAX_ROWS)
		.map(|r| {
			let mut row = vec![vec![span(r.name, "")]];
			if ttl {
				row.push(vec![span(r.ttl.unwrap_or(""), "num")]);
			}
			row.push(vec![span(r.kind, type_style(r.kind))]);
			row.push(vec![span(r.value, "code")]);
			row
		})
		.collect();
	build::table(cols, rows)
}

/// Whether the output has `dig`-style `;; X SECTION:` headings.
fn has_sections(texts: &[&str]) -> bool {
	texts
		.iter()
		.any(|l| l.starts_with(";; ") && l.ends_with(" SECTION:"))
}

/// `dig` default output: rcode badge and question, a table per section, query
/// stats as kv.
fn dig(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	dig_view(&texts(lines))
}

/// Reads `dig`-style sectioned output.
fn dig_view(texts: &[&str]) -> Option<Node> {
	let mut sections: Vec<(&str, Vec<Record<'_>>)> = Vec::new();
	let mut current: Option<usize> = None;
	let (mut rcode, mut stats, mut errors) = (None, Vec::new(), Vec::new());
	for &line in texts {
		if let Some(title) = line.strip_circumfix(";; ", " SECTION:") {
			sections.push((title, Vec::new()));
			current = Some(sections.len() - 1);
		} else if line.is_empty() {
			current = None;
		} else if let Some(rest) = line.strip_prefix(";; ") {
			if let Some(s) = after(rest, "status: ") {
				rcode = s.split(',').next();
			}
			for (key, name, style) in [
				("Query time: ", stencil_i18n::tr!("net.query_time"), ""),
				("SERVER: ", stencil_i18n::tr!("net.server"), "code"),
				("WHEN: ", stencil_i18n::tr!("net.when"), ""),
				("MSG SIZE  rcvd: ", stencil_i18n::tr!("net.size"), ""),
			] {
				if let Some(v) = rest.strip_prefix(key) {
					stats.push((label(name), vec![span(v, style)]));
				}
			}
			if rest.contains("timed out") || rest.contains("error") || rest.contains("no servers") {
				errors.push(rest);
			}
		} else if line.starts_with("dig: ") {
			errors.push(line);
		} else if let Some(i) = current {
			let rec = if sections[i].0 == "QUESTION" {
				line.strip_prefix(';').and_then(record)
			} else {
				record(line)
			};
			sections[i].1.extend(rec);
		} else if !line.starts_with(';')
			&& let Some(rec) = record(line)
		{
			match sections.last_mut() {
				Some((title, recs)) if *title == "ANSWER" => recs.push(rec),
				_ => sections.push(("ANSWER", vec![rec])),
			}
		}
	}
	if rcode.is_none() && sections.is_empty() {
		return None;
	}
	let mut c = Vec::new();
	let mut head = Vec::new();
	if let Some(r) = rcode {
		head.push(build::badge(r, rcode_tone(r)));
	}
	if let Some(q) = sections
		.iter()
		.find(|(t, _)| *t == "QUESTION")
		.and_then(|(_, r)| r.first())
	{
		head.push(build::text(vec![
			span(q.name, "strong"),
			span(" ", ""),
			span(q.kind, type_style(q.kind)),
		]));
	}
	if !head.is_empty() {
		c.push(build::row(head));
	}
	let answered = sections
		.iter()
		.any(|(t, r)| *t == "ANSWER" && !r.is_empty());
	if !answered && rcode.is_some() {
		c.push(build::text(vec![span(stencil_i18n::tr!("net.no_answer"), "muted")]));
	}
	for (title, recs) in sections
		.iter()
		.filter(|(t, r)| *t != "QUESTION" && !r.is_empty())
	{
		let name = build::sentence_case(title);
		let mut rows = vec![records_table(recs, true)];
		if recs.len() > MAX_ROWS {
			rows.push(build::overflow(recs.len() - MAX_ROWS));
		}
		let section = build::section(
			vec![span(name, "strong"), span(format!(" {}", recs.len()), "muted")],
			rows,
		);
		c.push(if *title == "ANSWER" || !answered {
			section
		} else {
			section.collapsed(true)
		});
	}
	if !errors.is_empty() {
		c.push(build::lines(
			errors
				.into_iter()
				.map(|e| build::text(vec![span(e, "error")]))
				.collect(),
		));
	}
	if !stats.is_empty() {
		c.push(build::kv(stats));
	}
	Some(build::col(c))
}

/// `dig +short`: one value per line, typed from the query type argument or the
/// value's shape.
fn dig_short(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let asked = ctx
		.args
		.iter()
		.map(|a| a.to_ascii_uppercase())
		.find(|a| DNS_TYPES.contains(&a.as_str()));
	let items: Vec<Item> = texts(lines)
		.into_iter()
		.filter(|l| !l.trim().is_empty() && !l.starts_with(';'))
		.take(MAX_ROWS)
		.map(|v| {
			let kind = asked.clone().or_else(|| {
				if v.parse::<Ipv4Addr>().is_ok() {
					Some("A".to_owned())
				} else {
					v.parse::<Ipv6Addr>().is_ok().then(|| "AAAA".to_owned())
				}
			});
			let value = kind.map(|k| {
				let style = type_style(&k);
				vec![span(k, style)]
			});
			Item { label: vec![span(v, "code")], value: value.unwrap_or_default(), ..Item::default() }
		})
		.collect();
	(!items.is_empty()).then(|| build::list(items))
}

/// Records table, server kv and error badges for `host`/`nslookup`.
fn lookup_view(
	recs: &[Record<'_>],
	server: Option<&str>,
	note: Option<&str>,
	errors: &[&str],
) -> Option<Node> {
	if recs.is_empty() && errors.is_empty() {
		return None;
	}
	let mut c: Vec<Node> = errors
		.iter()
		.map(|e| {
			build::row(vec![
				build::badge(stencil_i18n::tr!("net.error"), "error"),
				build::text(vec![span(*e, "")]),
			])
		})
		.collect();
	if !recs.is_empty() {
		c.push(records_table(recs, false));
		if recs.len() > MAX_ROWS {
			c.push(build::overflow(recs.len() - MAX_ROWS));
		}
	}
	let items: Vec<_> =
		[(stencil_i18n::tr!("net.server"), server), (stencil_i18n::tr!("net.answer"), note)]
			.into_iter()
			.filter_map(|(k, v)| Some((label(k), vec![span(v?, "muted")])))
			.collect();
	if !items.is_empty() {
		c.push(build::kv(items));
	}
	Some(build::col(c))
}

/// `host name`: one record per sentence; verbose (`-v`, `-a`) output reads like
/// `dig`.
fn host(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	if has_sections(&texts) {
		return dig_view(&texts);
	}
	let (mut recs, mut errors, mut server) = (Vec::new(), Vec::new(), None);
	let mut in_server = false;
	for line in texts {
		if line == "Using domain server:" {
			in_server = true;
		} else if line.is_empty() {
			in_server = false;
		} else if in_server {
			if let Some(a) = line.strip_prefix("Address:") {
				server = Some(a.trim());
			}
		} else if let Some(r) = HOST_KINDS.iter().find_map(|&(pat, kind)| {
			line
				.split_once(pat)
				.map(|(name, value)| Record { name, ttl: None, kind, value })
		}) {
			recs.push(r);
		} else if let Some(rest) = after(line, " not found: ") {
			errors.push(between(rest, '(', ')').unwrap_or(rest));
		} else if let Some(rest) = line.strip_prefix(";; ") {
			errors.push(rest);
		}
	}
	lookup_view(&recs, server, None, &errors)
}

/// `nslookup name`: server, then `Name:`/`Address:` pairs and `label = value`
/// records.
fn nslookup(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let (mut recs, mut errors) = (Vec::new(), Vec::new());
	let (mut server, mut server_addr, mut name, mut note) = (None, None, None, None);
	for line in texts(lines) {
		if let Some(v) = line.strip_prefix("Server:") {
			server = Some(v.trim());
		} else if let Some(v) = line.strip_prefix("Name:") {
			name = Some(v.trim());
		} else if let Some(v) = line.strip_prefix("Address:") {
			let v = v.trim();
			match name {
				Some(n) => recs.push(Record {
					name:  n,
					ttl:   None,
					kind:  if v.contains(':') { "AAAA" } else { "A" },
					value: v,
				}),
				None => server_addr = Some(v),
			}
		} else if line == "Non-authoritative answer:" {
			note = Some("non-authoritative");
		} else if line.starts_with("** ") || line.starts_with("*** ") {
			errors.push(line.trim_start_matches(['*', ' ']));
		} else if let Some((n, v)) = line.split_once(" has AAAA address ") {
			recs.push(Record { name: n, ttl: None, kind: "AAAA", value: v });
		} else if let Some((left, value)) = line.split_once(" = ")
			&& let Some((n, what)) = word(left)
			&& let Some(&(_, kind)) = NSLOOKUP_KINDS.iter().find(|(l, _)| *l == what)
		{
			recs.push(Record { name: n, ttl: None, kind, value: value.trim() });
		}
	}
	lookup_view(&recs, server_addr.or(server), note, &errors)
}

/// One hop of a route with its latency statistics.
struct Hop {
	/// Hop number (TTL).
	n:     u32,
	/// Responding hosts as (name, address when different).
	hosts: Vec<(String, Option<String>)>,
	/// Loss percentage.
	loss:  f64,
	/// Probes sent (mtr).
	sent:  Option<u32>,
	/// Last, average, best and worst RTT in ms; `None` without replies.
	rtt:   Option<[f64; 4]>,
	/// Annotations such as `!H`.
	notes: Vec<String>,
}

/// `traceroute`: hop lines with hosts, `(address)`, `N ms` probes and `*`
/// losses; continuation lines add hosts.
fn traceroute(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut dest = None;
	let mut hops: Vec<(Hop, Vec<f64>, u32)> = Vec::new();
	for line in texts(lines) {
		if let Some(rest) = line
			.strip_prefix("traceroute to ")
			.or_else(|| line.strip_prefix("traceroute6 to "))
		{
			dest = word(rest).map(|(name, tail)| (name, between(tail, '(', ')')));
			continue;
		}
		let tokens = if let Some((w, rest)) = word(line)
			&& let Ok(n) = w.parse::<u32>()
		{
			hops.push((
				Hop { n, hosts: Vec::new(), loss: 0.0, sent: None, rtt: None, notes: Vec::new() },
				Vec::new(),
				0,
			));
			rest
		} else if line.starts_with(char::is_whitespace) && !hops.is_empty() {
			line.trim_start()
		} else {
			continue;
		};
		let Some((hop, rtts, lost)) = hops.last_mut() else {
			continue;
		};
		let toks: Vec<&str> = tokens.split_whitespace().collect();
		let mut i = 0;
		while i < toks.len() {
			let tok = toks[i];
			if tok == "*" {
				*lost += 1;
			} else if let Some(ip) = tok.strip_circumfix('(', ')') {
				if let Some(last) = hop.hosts.last_mut() {
					last.1 = (last.0 != ip).then(|| ip.to_owned());
				}
			} else if tok.starts_with('!') {
				hop.notes.push(tok.to_owned());
			} else if let Ok(v) = tok.trim_end_matches("ms").parse::<f64>()
				&& (tok.ends_with("ms") || toks.get(i + 1) == Some(&"ms"))
			{
				rtts.push(v);
				if !tok.ends_with("ms") {
					i += 1;
				}
			} else if !tok.starts_with('[') && tok != "ms" {
				hop.hosts.push((tok.to_owned(), None));
			}
			i += 1;
		}
	}
	let hops: Vec<Hop> = hops
		.into_iter()
		.map(|(mut hop, rtts, lost)| {
			let sent = rtts.len() as u32 + lost;
			hop.loss = if sent == 0 {
				0.0
			} else {
				f64::from(lost) * 100.0 / f64::from(sent)
			};
			hop.rtt = rtts.last().map(|&last| {
				let avg = rtts.iter().sum::<f64>() / rtts.len() as f64;
				[
					last,
					avg,
					rtts.iter().copied().fold(f64::INFINITY, f64::min),
					rtts.iter().copied().fold(0.0, f64::max),
				]
			});
			hop
		})
		.collect();
	let mut head = vec![span(stencil_i18n::tr!("net.to"), "muted")];
	if let Some((name, ip)) = dest {
		head.push(span(name, "strong"));
		if let Some(ip) = ip.filter(|ip| *ip != name) {
			head.push(span(format!(" {ip}"), "muted"));
		}
	}
	trace_view(head, &hops, false)
}

/// `mtr --report`: `N.|-- host  Loss% Snt Last Avg Best Wrst StDev` rows.
fn mtr(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut source = None;
	let mut hops = Vec::new();
	for line in texts(lines) {
		if let Some(rest) = line.strip_prefix("HOST: ") {
			source = word(rest).map(|(w, _)| w);
			continue;
		}
		let f: Vec<&str> = line.split_whitespace().collect();
		let Some(n) = f
			.first()
			.and_then(|w| w.split_once('.'))
			.and_then(|(n, _)| n.parse::<u32>().ok())
		else {
			continue;
		};
		if f.len() < 9 {
			continue;
		}
		let (host, nums) = f[1..].split_at(f.len() - 8);
		let Ok(loss) = nums[0].trim_end_matches('%').parse::<f64>() else {
			continue;
		};
		let Ok(sent) = nums[1].parse::<u32>() else {
			continue;
		};
		let Some(v) = nums[2..6]
			.iter()
			.map(|v| v.parse::<f64>().ok())
			.collect::<Option<Vec<_>>>()
		else {
			continue;
		};
		let name = host.join(" ");
		hops.push(Hop {
			n,
			hosts: if name == "???" {
				Vec::new()
			} else {
				vec![(name, None)]
			},
			loss,
			sent: Some(sent),
			rtt: (loss < 100.0).then(|| [v[0], v[1], v[2], v[3]]),
			notes: Vec::new(),
		});
	}
	let head = source
		.map_or_default(|s| vec![span(stencil_i18n::tr!("net.from"), "muted"), span(s, "strong")]);
	trace_view(head, &hops, true)
}

/// A bar of `BAR` cells filled to `frac`, in eighths.
fn latency_bar(frac: f64) -> String {
	let eighths = (frac.clamp(0.0, 1.0) * (BAR * 8) as f64).round() as usize;
	let mut s = "█".repeat(eighths / 8);
	s.push_str(EIGHTHS[eighths % 8]);
	s
}

/// Hop table: host, loss toned, latencies and a bar relative to the slowest
/// hop's average.
fn trace_view(mut head: Vec<Span>, hops: &[Hop], mtr: bool) -> Option<Node> {
	if hops.is_empty() {
		return None;
	}
	let slowest = hops
		.iter()
		.filter_map(|h| h.rtt.map(|r| r[1]))
		.fold(0.0, f64::max);
	let num = |id: &'static str, h: std::borrow::Cow<'static, str>, priority: i32| Col {
		align: Align::End,
		priority,
		..Col::new(id, h)
	};
	let mut cols = vec![
		num("hop", "#".into(), 1),
		Col { grow: 1.0, ..Col::new("host", stencil_i18n::tr!("net.host")) },
		num("loss", stencil_i18n::tr!("net.loss"), 0),
	];
	if mtr {
		cols.push(num("sent", stencil_i18n::tr!("net.sent"), -2));
		cols.push(num("last", stencil_i18n::tr!("net.last"), -2));
	}
	cols.extend([
		num("avg", stencil_i18n::tr!("net.avg"), 0),
		num("best", stencil_i18n::tr!("net.best"), -1),
		num("worst", stencil_i18n::tr!("net.worst"), -1),
		Col { priority: -1, ..Col::new("bar", stencil_i18n::tr!("net.latency")) },
	]);
	let latency =
		|v: Option<f64>| v.map_or_else(|| vec![span("—", "muted")], |v| vec![span(ms(v), "num")]);
	let rows = hops
		.iter()
		.take(MAX_ROWS)
		.map(|h| {
			let mut host = Vec::new();
			for (i, (name, ip)) in h.hosts.iter().enumerate() {
				if i > 0 {
					host.push(span(", ", "muted"));
				}
				host.push(span(name.as_str(), ""));
				if let Some(ip) = ip {
					host.push(span(format!(" {ip}"), "muted"));
				}
			}
			if host.is_empty() {
				host.push(span("*", "muted"));
			}
			host.extend(h.notes.iter().map(|n| span(format!(" {n}"), "warning")));
			let mut row = vec![vec![span(h.n.to_string(), "muted")], host, vec![span(
				percent(h.loss),
				loss_tone(h.loss),
			)]];
			if mtr {
				row.push(vec![span(h.sent.map_or_default(|s| s.to_string()), "num")]);
				row.push(latency(h.rtt.map(|r| r[0])));
			}
			row.push(latency(h.rtt.map(|r| r[1])));
			row.push(latency(h.rtt.map(|r| r[2])));
			row.push(latency(h.rtt.map(|r| r[3])));
			let bar = h
				.rtt
				.filter(|_| slowest > 0.0)
				.map_or_default(|r| latency_bar(r[1] / slowest));
			row.push(vec![span(bar, "accent")]);
			row
		})
		.collect();
	head.push(span(stencil_i18n::tr!("net.hops", count = hops.len()), "muted"));
	let mut c = vec![build::text(head), build::table(cols, rows)];
	if hops.len() > MAX_ROWS {
		c.push(build::overflow(hops.len() - MAX_ROWS));
	}
	Some(build::col(c))
}

#[cfg(test)]
mod tests {
	use serde_json::Value;
	use stencil_term::Invocation;

	use super::*;
	use crate::testing;

	/// The family's lens for `line`, as the registry would open it.
	fn lens(line: &str) -> Option<Box<dyn Lens>> {
		let run = Invocation { line, typed: line, cwd: None };
		open(&Command::parse(&run)?)
	}

	/// Final view of `fixture` read by the lens for `line`.
	fn view(line: &str, fixture: &str) -> Node {
		testing::view(lens(line).expect("recognized"), fixture, 0).expect("view")
	}

	/// Concatenated text of a span array.
	fn spans(v: &Value) -> String {
		v.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s["t"].as_str())
			.collect()
	}

	/// Value text and first span style of kv item `key` anywhere in `node`.
	fn kv(node: &Node, key: &str) -> Option<(String, String)> {
		testing::find(node, "kv")
			.into_iter()
			.flat_map(|n| n["p"]["items"].as_array().into_iter().flatten())
			.find_map(|item| {
				(spans(&item["k"]) == key)
					.then(|| (spans(&item["v"]), item["v"][0]["s"].as_str().unwrap_or("").to_owned()))
			})
	}

	/// Text of column `col` in every row of the first table.
	fn column(node: &Node, col: &str) -> Vec<String> {
		let table = testing::find(node, "table")[0];
		table["p"]["rows"]
			.as_array()
			.unwrap()
			.iter()
			.map(|r| spans(&r["cells"][col]))
			.collect()
	}

	/// Style of the first span of `col` in row `row` of the first table.
	fn style(node: &Node, row: usize, col: &str) -> String {
		testing::find(node, "table")[0]["p"]["rows"][row]["cells"][col][0]["s"]
			.as_str()
			.unwrap_or("")
			.to_owned()
	}

	/// Text and tone of every badge.
	fn badges(node: &Node) -> Vec<(String, String)> {
		testing::find(node, "badge")
			.iter()
			.map(|b| {
				(
					b["p"]["text"].as_str().unwrap_or("").to_owned(),
					b["p"]["tone"].as_str().unwrap_or("").to_owned(),
				)
			})
			.collect()
	}

	#[test]
	fn ping_summary_overrides_running_stats() {
		let v = view("ping -c 5 127.0.0.1", include_str!("../tests/fixtures/net/ping_mac.txt"));
		assert_eq!(kv(&v, "Host").unwrap().0, "127.0.0.1");
		assert!(kv(&v, "Address").is_none(), "address equal to the host is not repeated");
		assert_eq!(kv(&v, "Received").unwrap().0, "5 of 5");
		assert_eq!(kv(&v, "Loss").unwrap(), ("0%".to_owned(), "success".to_owned()));
		assert_eq!(kv(&v, "Min").unwrap().0, "0.085 ms");
		assert_eq!(kv(&v, "StdDev").unwrap().0, "0.015 ms");
		assert!(kv(&v, "Current").is_none(), "no current sample once finished");
		assert_eq!(
			testing::find(&v, "chart")[0]["p"]["series"]
				.as_array()
				.unwrap()
				.len(),
			5
		);
	}

	#[test]
	fn ping_timeouts_count_as_loss_while_running() {
		let fixture = include_str!("../tests/fixtures/net/ping_mac_loss.txt");
		let mut lens = lens("ping 10.255.255.1").unwrap();
		for line in testing::lines(fixture)
			.iter()
			.take_while(|l| !l.text.starts_with("---"))
		{
			lens.line(line);
		}
		let live = lens.view().unwrap();
		assert_eq!(kv(&live, "Host").unwrap().0, "10.255.255.1");
		assert_eq!(kv(&live, "Current").unwrap(), ("timeout".to_owned(), "warning".to_owned()));
		assert_eq!(kv(&live, "Received").unwrap().0, "0 of 3");
		assert_eq!(kv(&live, "Loss").unwrap(), ("100%".to_owned(), "error".to_owned()));
		assert!(kv(&live, "Avg").is_none());
		let done = view("ping 10.255.255.1", fixture);
		assert_eq!(kv(&done, "Received").unwrap().0, "0 of 4");
	}

	#[test]
	fn ping_linux_partial_loss() {
		let v =
			view("ping -O example.com", include_str!("../tests/fixtures/net/ping_linux_loss.txt"));
		assert_eq!(kv(&v, "Address").unwrap().0, "93.184.215.14");
		assert_eq!(kv(&v, "Loss").unwrap(), ("40%".to_owned(), "warning".to_owned()));
		assert_eq!(kv(&v, "Avg").unwrap().0, "12.8 ms");
		let series = &testing::find(&v, "chart")[0]["p"]["series"];
		assert_eq!(series.as_array().unwrap().len(), 5);
		assert_eq!(series[2]["value"].as_f64(), Some(0.0));
	}

	#[test]
	fn ping_error_before_any_output_unwraps() {
		assert!(
			testing::view(
				lens("ping nosuchhost").unwrap(),
				"ping: cannot resolve nosuchhost: Unknown host\n",
				68
			)
			.is_none()
		);
	}

	#[test]
	fn curl_include_json_body() {
		let v = view(
			"curl -si https://api.github.com/repos/rust-lang/rust",
			include_str!("../tests/fixtures/net/curl_i_json.txt"),
		);
		assert_eq!(badges(&v), [("200".to_owned(), "success".to_owned())]);
		assert_eq!(kv(&v, "content-type").unwrap().0, "application/json; charset=utf-8");
		let header = testing::find(&v, "kv")[0]["p"]["items"][0]["k"][0]["s"]
			.as_str()
			.unwrap();
		assert_eq!(header, "info");
		assert!(!testing::find(&v, "tree").is_empty());
		assert!(testing::find(&v, "code").is_empty());
	}

	#[test]
	fn curl_include_html_body_is_code() {
		let v =
			view("curl -i https://example.com", include_str!("../tests/fixtures/net/curl_i_html.txt"));
		let code = testing::find(&v, "code");
		assert_eq!(code[0]["p"]["lang"], "html");
		assert!(
			code[0]["p"]["text"]
				.as_str()
				.unwrap()
				.starts_with("<!doctype html>")
		);
	}

	#[test]
	fn curl_redirect_keeps_earlier_responses_collapsed() {
		let out = "HTTP/1.1 301 Moved Permanently\nlocation: https://example.com/\n\nHTTP/2 \
		           404\ncontent-type: text/plain\n\nnot here\n";
		let v = view("curl -iL http://example.com", out);
		assert_eq!(badges(&v), [("404".to_owned(), "warning".to_owned())]);
		let redirect = testing::find(&v, "section")[0];
		assert_eq!(redirect["p"]["collapsed"], true);
		assert_eq!(spans(&redirect["p"]["head"]), "HTTP/1.1 301 Moved Permanently");
		assert_eq!(testing::find(&v, "code")[0]["p"]["lang"], "text");
	}

	#[test]
	fn curl_verbose_sections() {
		let v = view("curl -v https://example.com", include_str!("../tests/fixtures/net/curl_v.txt"));
		let sections = testing::find(&v, "section");
		let heads: Vec<String> = sections.iter().map(|s| spans(&s["p"]["head"])).collect();
		assert_eq!(heads[0], "Connection 34");
		assert_eq!(heads[1], "Request GET / HTTP/2");
		assert_eq!(heads[2], "Response HTTP/2");
		assert_eq!(sections[0]["p"]["collapsed"], true);
		assert_eq!(kv(sections[1], "User-Agent").unwrap().0, "curl/8.7.1");
		assert_eq!(kv(sections[2], "server").unwrap().0, "cloudflare");
		assert_eq!(badges(&v), [("200".to_owned(), "success".to_owned())]);
		assert_eq!(testing::find(&v, "code")[0]["p"]["lang"], "html");
	}

	#[test]
	fn curl_body_json_and_errors() {
		let v = view("curl -s https://api.example.com/x", "{\"ok\": true, \"n\": [1, 2]}\n");
		assert_eq!(testing::find(&v, "tree").len(), 1);
		assert!(
			testing::view(
				lens("curl -s https://nope.invalid").unwrap(),
				"curl: (6) Could not resolve host: nope.invalid\n",
				6
			)
			.is_none()
		);
	}

	#[test]
	fn curl_download_progress() {
		let v = view(
			"curl -o big.bin https://speed.cloudflare.com/__down",
			include_str!("../tests/fixtures/net/curl_o.txt"),
		);
		assert_eq!(testing::find(&v, "progress")[0]["p"]["value"].as_f64(), Some(1.0));
		assert_eq!(kv(&v, "Received").unwrap().0, "19.0M");
		assert_eq!(kv(&v, "Average speed").unwrap().0, "4252k/s");
	}

	#[test]
	fn curl_declines_write_out_and_bare() {
		assert!(lens("curl -s -w '%{http_code}' https://example.com").is_none());
		assert!(lens("curl --help").is_none());
		assert!(lens("curl").is_none());
	}

	#[test]
	fn curl_bundled_and_attached_options() {
		let json_body = "{\"ok\": true}\n";
		// `-dhello` posts data, its letters aren't bundled `-h`/`-e` flags.
		let v = view("curl -sdhello https://example.com", json_body);
		assert_eq!(testing::find(&v, "tree").len(), 1);
		// `-so -` writes the body to stdout even though `-o` is present.
		let to_stdout = view("curl -so - https://example.com", json_body);
		assert_eq!(testing::find(&to_stdout, "tree").len(), 1);
		assert!(testing::find(&to_stdout, "progress").is_empty());
		// `-sD-` dumps headers to stdout before the body.
		let dump = view(
			"curl -sD- https://example.com",
			include_str!("../tests/fixtures/net/curl_i_json.txt"),
		);
		assert_eq!(badges(&dump), [("200".to_owned(), "success".to_owned())]);
		// A digit inside a bundle doesn't hide `-v`.
		let verbose =
			view("curl -4sv https://example.com", include_str!("../tests/fixtures/net/curl_v.txt"));
		assert!(testing::find(&verbose, "section").len() >= 3);
		// `:` is short `--next`: options after it in the same word are ignored by
		// curl (`-:h` doesn't print help, `-s:v` doesn't turn on verbose), while
		// options before it still apply (`-sv:` is verbose).
		let json = "{\"ok\": true}\n";
		assert!(lens("curl -s https://example.com/a -:h https://example.com/b").is_some());
		let after_colon_o = view("curl -s https://example.com/a -:oout https://example.com/b", json);
		assert_eq!(testing::find(&after_colon_o, "tree").len(), 1);
		assert!(testing::find(&after_colon_o, "progress").is_empty());
		let sv_colon = view("curl -s https://example.com/a -s:v https://example.com/b", json);
		assert_eq!(testing::find(&sv_colon, "tree").len(), 1);
		assert!(testing::find(&sv_colon, "section").is_empty());
		let before_colon_v = view(
			"curl -s https://example.com/a -sv: https://example.com/b",
			include_str!("../tests/fixtures/net/curl_v.txt"),
		);
		assert!(testing::find(&before_colon_v, "section").len() >= 3);
	}

	#[test]
	fn curl_option_values_are_not_flags() {
		// `-d`/`--data` values that look like flags belong to `-d`, not curl.
		assert!(lens("curl -d -h https://example.com").is_some());
		assert!(lens("curl -d --help https://example.com").is_some());
		assert!(lens("curl -d -w https://example.com").is_some());
		// An option value of `-v` or `-i` doesn't switch the lens.
		let v = view("curl -A -v https://example.com", "{\"ok\": true}\n");
		assert_eq!(testing::find(&v, "tree").len(), 1);
		assert!(testing::find(&v, "section").is_empty());
		let no_headers = view("curl -H -i https://example.com", "{\"ok\": true}\n");
		assert_eq!(testing::find(&no_headers, "tree").len(), 1);
		// `--output-dir` consumes its value even when that value looks like `-v`.
		let dir = view(
			"curl --output-dir -v -o out.json https://example.com",
			include_str!("../tests/fixtures/net/curl_o.txt"),
		);
		assert!(!testing::find(&dir, "progress").is_empty());
		assert!(testing::find(&dir, "section").is_empty());
		// Real decline flags still decline.
		assert!(lens("curl -h https://example.com").is_none());
		assert!(lens("curl -sw '%{http_code}' https://example.com").is_none());
	}

	#[test]
	fn curl_per_url_output_destinations() {
		let json_body = "{\"ok\": true}\n";
		// First URL goes to stdout, second to a file: the body lens renders the
		// first response, not the download summary.
		let mixed =
			view("curl -o - http://example.com/a -so body.json http://example.com/b", json_body);
		assert_eq!(testing::find(&mixed, "tree").len(), 1);
		assert!(testing::find(&mixed, "progress").is_empty());
		assert!(badges(&mixed).is_empty());
		// Every URL saving to a file uses the download view.
		let all_files = view(
			"curl -o a.json http://example.com/a -o b.json http://example.com/b",
			include_str!("../tests/fixtures/net/curl_o.txt"),
		);
		assert!(!testing::find(&all_files, "progress").is_empty());
		// First URL saved to a file and a later one to stdout renders the
		// response that lands on the terminal.
		let later_stdout =
			view("curl -o body.json http://example.com/a -o - http://example.com/b", json_body);
		assert_eq!(testing::find(&later_stdout, "tree").len(), 1);
		assert!(testing::find(&later_stdout, "progress").is_empty());
		assert!(badges(&later_stdout).is_empty());
	}

	#[test]
	fn curl_remote_name_all_and_output_overrides() {
		let json_body = "{\"ok\": true}\n";
		let download = include_str!("../tests/fixtures/net/curl_o.txt");
		// `--remote-name-all` makes every URL save to its remote name.
		let all = view("curl --remote-name-all http://example.com/a http://example.com/b", download);
		assert!(!testing::find(&all, "progress").is_empty());
		// An explicit `-o -` overrides the remote-name default for its URL.
		let stdout = view("curl --remote-name-all -o - http://example.com/a", json_body);
		assert_eq!(testing::find(&stdout, "tree").len(), 1);
		assert!(testing::find(&stdout, "progress").is_empty());
		// URLs before the switch keep the stdout default.
		let ordered = view("curl http://example.com/a --remote-name-all", json_body);
		assert_eq!(testing::find(&ordered, "tree").len(), 1);
	}

	#[test]
	fn curl_config_file_urls_are_transfers() {
		let json_body = "{\"ok\": true}\n";
		let download = include_str!("../tests/fixtures/net/curl_o.txt");
		// A config file supplies the URL when the command line has none.
		let separate = view("curl -K config.txt", json_body);
		assert_eq!(testing::find(&separate, "tree").len(), 1);
		let long = view("curl --config config.txt", json_body);
		assert_eq!(testing::find(&long, "tree").len(), 1);
		let inline = view("curl --config=config.txt", json_body);
		assert_eq!(testing::find(&inline, "tree").len(), 1);
		let attached = view("curl -sKconfig.txt", json_body);
		assert_eq!(testing::find(&attached, "tree").len(), 1);
		// Output options pair with the config URL like a positional URL.
		let saved = view("curl -K config.txt -o out.json", download);
		assert!(!testing::find(&saved, "progress").is_empty());
		let stdout = view("curl -o - -K config.txt", json_body);
		assert_eq!(testing::find(&stdout, "tree").len(), 1);
		// `-K` with no value is an incomplete command, not a transfer.
		assert!(lens("curl -K").is_none());
	}

	#[test]
	fn curl_header_dumps_with_output_files() {
		let json_body = "{\"ok\": true}\n";
		let include = include_str!("../tests/fixtures/net/curl_i_json.txt");
		let download = include_str!("../tests/fixtures/net/curl_o.txt");
		// Dumping headers to a file leaves only the body on stdout.
		let dumped = view("curl -D headers.txt http://example.com", json_body);
		assert_eq!(testing::find(&dumped, "tree").len(), 1);
		assert!(badges(&dumped).is_empty());
		// Dumping headers to stdout with a body still going to stdout shows both.
		let stdout = view("curl -D - http://example.com", include);
		assert_eq!(badges(&stdout), [("200".to_owned(), "success".to_owned())]);
		// A header-only request uses the headers view.
		let head = view("curl -I http://example.com", include);
		assert_eq!(badges(&head), [("200".to_owned(), "success".to_owned())]);
		// Headers dumped to stdout for a mix of file and stdout transfers.
		let mixed =
			view("curl -D - -o body.json http://example.com/a -o - http://example.com/b", include);
		assert_eq!(badges(&mixed), [("200".to_owned(), "success".to_owned())]);
		// Only bodies saved to files use the download view.
		let files = view("curl -D headers.txt -o out.txt http://example.com", download);
		assert!(!testing::find(&files, "progress").is_empty());
		// A header dump to stdout shows even when every body goes to a file.
		let headers_only = view("curl -sD - -o /dev/null http://example.com", include);
		assert_eq!(badges(&headers_only), [("200".to_owned(), "success".to_owned())]);
	}

	#[test]
	fn curl_next_starts_new_operation() {
		let json_body = "{\"ok\": true}\n";
		let include = include_str!("../tests/fixtures/net/curl_i_json.txt");
		let download = include_str!("../tests/fixtures/net/curl_o.txt");
		// `--next` resets `--remote-name-all`: the second URL prints to stdout.
		let reset_remote = view(
			"curl -s --remote-name-all http://example.com/a --next -s http://example.com/b",
			json_body,
		);
		assert_eq!(testing::find(&reset_remote, "tree").len(), 1);
		assert!(testing::find(&reset_remote, "progress").is_empty());
		// `-:` is the short spelling and also starts a new operation.
		let short =
			view("curl -s --remote-name-all http://example.com/a -: http://example.com/b", json_body);
		assert_eq!(testing::find(&short, "tree").len(), 1);
		assert!(testing::find(&short, "progress").is_empty());
		// Output slots don't pair with URLs in the next operation.
		let outputs =
			view("curl -s -o x -o y http://example.com/a --next -s http://example.com/b", json_body);
		assert_eq!(testing::find(&outputs, "tree").len(), 1);
		assert!(testing::find(&outputs, "progress").is_empty());
		// Header switches reset per operation, while headers from an operation
		// writing to stdout still choose the headers-included view.
		let headers = view(
			"curl -s -i http://example.com/a --next -s --no-include http://example.com/b",
			include,
		);
		assert_eq!(badges(&headers), [("200".to_owned(), "success".to_owned())]);
		// Headers saved to a file by the first operation don't affect the stdout
		// response of the next one.
		let saved_headers =
			view("curl -s -i -o a.txt http://example.com/a --next -s http://example.com/b", json_body);
		assert_eq!(testing::find(&saved_headers, "tree").len(), 1);
		assert!(badges(&saved_headers).is_empty());
		// A later operation can turn headers back on.
		let later_headers =
			view("curl -s http://example.com/a --next -s -i http://example.com/b", include);
		assert_eq!(badges(&later_headers), [("200".to_owned(), "success".to_owned())]);
		// Both operations saving to files still use the download view.
		let all_files = view(
			"curl -s --remote-name-all http://example.com/a --next --remote-name-all \
			 http://example.com/b",
			download,
		);
		assert!(!testing::find(&all_files, "progress").is_empty());
	}

	#[test]
	fn curl_inverse_header_switches_in_order() {
		let json_body = "{\"ok\": true}\n";
		// `-4si` turns headers on, then `--no-show-headers` turns them back off.
		let off = view("curl -4si --no-show-headers http://example.com", json_body);
		assert_eq!(testing::find(&off, "tree").len(), 1);
		assert!(badges(&off).is_empty());
		// `-i` after `--no-show-headers` turns headers back on.
		let on = view(
			"curl -4s --no-show-headers -i http://example.com",
			include_str!("../tests/fixtures/net/curl_i_json.txt"),
		);
		assert_eq!(badges(&on), [("200".to_owned(), "success".to_owned())]);
	}

	#[test]
	fn curl_expand_long_options() {
		let json_body = "{\"ok\": true}\n";
		// `--help` is the value of `--data-raw`, not curl's help switch.
		let v = view("curl --expand-data-raw --help http://example.com", json_body);
		assert_eq!(testing::find(&v, "tree").len(), 1);
		let inline = view("curl --expand-data-raw=--help http://example.com", json_body);
		assert_eq!(testing::find(&inline, "tree").len(), 1);
		// Without placeholders an expanded output value is a plain literal.
		let stdout = view("curl --expand-output - http://example.com", json_body);
		assert_eq!(testing::find(&stdout, "tree").len(), 1);
		assert!(testing::find(&stdout, "progress").is_empty());
		// A literal `%` isn't an expansion placeholder.
		let percent = view(
			"curl --expand-output '100%.json' http://example.com",
			include_str!("../tests/fixtures/net/curl_o.txt"),
		);
		assert!(!testing::find(&percent, "progress").is_empty());
		// Unresolvable variable placeholders deciding the output mode decline.
		assert!(lens("curl --expand-output={{out}} http://example.com").is_none());
		// `--expand-` on a flag option like `--expand-head` isn't followed by a
		// value word.
		assert!(lens("curl --expand-head http://example.com").is_some());
	}

	#[test]
	fn curl_urls_from_walker_not_raw_operands() {
		let json_body = "{\"ok\": true}\n";
		let eq_url = view("curl --url=https://api.example.com/x", json_body);
		assert_eq!(testing::find(&eq_url, "tree").len(), 1);
		let sep_url = view("curl --url https://api.example.com/x", json_body);
		assert_eq!(testing::find(&sep_url, "tree").len(), 1);
		// `-d` consumes its operand, leaving no URL at all.
		assert!(lens("curl -d hello").is_none());
		// After `--` every operand is a positional URL, even `--url=…` or `-i`.
		assert!(lens("curl -- --url=foo").is_some());
		let dash_url = view("curl -- -i", json_body);
		assert_eq!(testing::find(&dash_url, "tree").len(), 1);
		assert!(badges(&dash_url).is_empty());
	}

	#[test]
	fn xh_colored_json() {
		let v =
			view("xh https://httpbin.org/json", include_str!("../tests/fixtures/net/xh_json.txt"));
		assert_eq!(badges(&v), [("200 OK".to_owned(), "success".to_owned())]);
		assert_eq!(kv(&v, "server").unwrap().0, "gunicorn/19.9.0");
		assert_eq!(testing::find(&v, "tree").len(), 1);
	}

	#[test]
	fn wget_download() {
		let v = view(
			"wget https://speed.cloudflare.com/__down?bytes=5000000",
			include_str!("../tests/fixtures/net/wget.txt"),
		);
		assert_eq!(badges(&v), [("200 OK".to_owned(), "success".to_owned())]);
		assert_eq!(testing::find(&v, "progress")[0]["p"]["value"].as_f64(), Some(1.0));
		assert_eq!(kv(&v, "File").unwrap(), ("/tmp/netfx/w.bin".to_owned(), "path".to_owned()));
		assert_eq!(kv(&v, "Length").unwrap().0, "4.8M");
		assert_eq!(kv(&v, "Time").unwrap().0, "1.4s");
		assert!(lens("wget -O - https://example.com").is_none());
	}

	#[test]
	fn dig_answer_section() {
		let v = view("dig example.com", include_str!("../tests/fixtures/net/dig.txt"));
		assert_eq!(badges(&v), [("NOERROR".to_owned(), "success".to_owned())]);
		assert_eq!(column(&v, "value"), ["104.20.23.154", "172.66.147.243"]);
		assert_eq!(column(&v, "ttl"), ["137", "137"]);
		assert_eq!(column(&v, "type"), ["A", "A"]);
		assert_eq!(style(&v, 0, "type"), "info");
		assert_eq!(kv(&v, "Query time").unwrap().0, "89 msec");
		assert_eq!(kv(&v, "Server").unwrap().0, "192.168.10.1#53(192.168.10.1)");
	}

	#[test]
	fn dig_keeps_records_under_empty_and_non_ascii_headings() {
		for (title, label) in [("", ""), ("éTAT", "état"), ("ANSWER", "Answer")] {
			let output = format!(";; {title} SECTION:\nexample.com. 60 IN A 192.0.2.1\n");
			let v = view("dig example.com", &output);
			assert_eq!(testing::find(&v, "section")[0]["p"]["head"][0]["t"], label);
			assert_eq!(column(&v, "value"), ["192.0.2.1"]);
		}
	}

	#[test]
	fn dig_nxdomain_has_no_answer() {
		let out = ";; ->>HEADER<<- opcode: QUERY, status: NXDOMAIN, id: 1\n;; QUESTION \
		           SECTION:\n;nope.invalid.\t\tIN\tA\n\n;; AUTHORITY \
		           SECTION:\n.\t\t86400\tIN\tSOA\ta.root-servers.net. nstld.verisign-grs.com. 1 \
		           1800 900 604800 86400\n";
		let v = view("dig nope.invalid", out);
		assert_eq!(badges(&v), [("NXDOMAIN".to_owned(), "error".to_owned())]);
		let authority = testing::find(&v, "section")[0];
		assert_ne!(authority["p"]["collapsed"], true, "authority stays open without an answer");
		assert_eq!(column(&v, "type"), ["SOA"]);
	}

	#[test]
	fn dig_short_list_types_values() {
		let v = view("dig +short example.com", include_str!("../tests/fixtures/net/dig_short.txt"));
		let items = testing::find(&v, "item");
		assert_eq!(items.len(), 2);
		assert_eq!(spans(&items[0]["p"]["value"]), "A");
		let mx = view("dig +short mx example.com", "10 mail.example.com.\n");
		assert_eq!(spans(&testing::find(&mx, "item")[0]["p"]["value"]), "MX");
	}

	#[test]
	fn host_records() {
		let v = view("host example.com", include_str!("../tests/fixtures/net/host.txt"));
		assert_eq!(column(&v, "type"), ["A", "A", "AAAA", "AAAA", "MX"]);
		assert_eq!(column(&v, "value")[4], "0 .");
		let missing = view("host nope.invalid", "Host nope.invalid not found: 3(NXDOMAIN)\n");
		assert_eq!(badges(&missing)[0].1, "error");
		assert!(lens("host").is_none());
	}

	#[test]
	fn nslookup_records_and_server() {
		let v = view("nslookup example.com", include_str!("../tests/fixtures/net/nslookup.txt"));
		assert_eq!(column(&v, "value"), ["172.66.147.243", "104.20.23.154"]);
		assert_eq!(kv(&v, "Server").unwrap().0, "192.168.10.1#53");
		assert_eq!(kv(&v, "Answer").unwrap().0, "non-authoritative");
		let cname = view(
			"nslookup www.example.com",
			"www.example.com\tcanonical name = example.com.\nName:\texample.com\nAddress: \
			 2606:4700::1\n",
		);
		assert_eq!(column(&cname, "type"), ["CNAME", "AAAA"]);
	}

	#[test]
	fn traceroute_stars_and_multiple_hosts() {
		let v = view("traceroute example.com", include_str!("../tests/fixtures/net/traceroute.txt"));
		assert_eq!(column(&v, "hop"), ["1", "2", "3", "4", "5", "6", "7", "8"]);
		let hosts = column(&v, "host");
		assert_eq!(hosts[1], "arrisatom 192.168.0.1");
		assert_eq!(hosts[3], "*");
		assert_eq!(hosts[6], "188.114.100.37, 188.114.100.31, 188.114.100.43");
		assert_eq!(column(&v, "loss")[3], "100%");
		assert_eq!(style(&v, 3, "loss"), "error");
		assert_eq!(column(&v, "avg")[3], "—");
		assert_eq!(column(&v, "loss")[5], "33.3%");
		assert_eq!(style(&v, 5, "loss"), "warning");
		let bars = column(&v, "bar");
		assert_eq!(bars[3], "");
		assert_eq!(bars.iter().map(|b| b.chars().count()).max(), Some(BAR));
		assert_eq!(bars[4].chars().count(), BAR, "hop 5 has the slowest average");
	}

	#[test]
	fn mtr_report() {
		let v = view(
			"mtr --report -c 10 example.com",
			include_str!("../tests/fixtures/net/mtr_report.txt"),
		);
		assert_eq!(column(&v, "host"), [
			"192.168.10.1",
			"arrisatom",
			"10.39.64.1",
			"*",
			"185.89.136.42",
			"104.20.23.154"
		]);
		assert_eq!(column(&v, "sent")[0], "10");
		assert_eq!(column(&v, "avg")[2], "20.3 ms");
		assert_eq!(column(&v, "avg")[3], "—");
		assert_eq!(style(&v, 3, "loss"), "error");
		assert_eq!(column(&v, "loss")[4], "20%");
		assert_eq!(style(&v, 4, "loss"), "warning");
		assert!(lens("mtr example.com").is_none());
		assert!(lens("mtr -r --json example.com").is_none());
	}

	#[test]
	fn registry_recognizes_family() {
		assert_eq!(testing::recognize("ping -c 3 example.com").as_deref(), Some("net.ping"));
		assert_eq!(testing::recognize("curl -i https://example.com").as_deref(), Some("net.http"));
		assert_eq!(testing::recognize("dig example.com").as_deref(), Some("net.dns"));
		assert_eq!(testing::recognize("traceroute example.com").as_deref(), Some("net.trace"));
	}
}
