use jiff::Timestamp;

use super::*;
use crate::yaml;

const CI: &str = r#"name: CI
on:
  push:
    branches: [main, 'release/**']
    paths-ignore: ['docs/**']
  pull_request:
  schedule:
    - cron: '0 6 * * 1'
    - cron: '*/15 * * * *'
  workflow_dispatch:
    inputs:
      level:
        description: Log level
        required: true
        default: warning
        type: choice
        options: [info, warning, debug]
permissions:
  contents: read
  id-token: write
env:
  TOKEN: ${{ secrets.NPM_TOKEN }}
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: cargo clippy
  build:
    needs: lint
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-14, windows-latest]
        toolchain: [stable, nightly]
        exclude:
          - os: windows-latest
            toolchain: nightly
        include:
          - os: ubuntu-latest
            experimental: true
          - os: ubuntu-24.04-arm
            toolchain: stable
    steps:
      - uses: actions/checkout@v4
      - id: version
        run: echo "v=1" >> "$GITHUB_OUTPUT"
      - name: Test
        if: ${{ matrix.experimental }}
        run: cargo test --target ${{ matrix.toolchain }}
        shell: bash
  deploy:
    needs: [build, lint]
    if: startsWith(github.ref, 'refs/tags/')
    environment:
      name: production
      url: https://example.com
    runs-on: [self-hosted, linux]
    steps:
      - uses: some/deployer@main
      - run: deploy --key ${{ secrets.DEPLOY_KEY }} --region ${{ vars.REGION }}
  call:
    needs: build
    uses: ./.github/workflows/reusable.yml
"#;

fn model(text: &str) -> (Tree, Workflow) {
	let tree = yaml::parse(text);
	assert!(tree.errors.is_empty(), "{:?}", tree.errors);
	let wf = Workflow::read(&tree);
	(tree, wf)
}

/// Problems as (the text at fault, message, fix).
fn problems(text: &str) -> Vec<(String, String, Option<String>)> {
	let (tree, wf) = model(text);
	lint(&wf, &tree, text)
		.into_iter()
		.map(|p| (text[p.span].to_owned(), p.message, p.fix.map(|f| f.0)))
		.collect()
}

#[test]
fn reads_triggers_jobs_and_references() {
	let (_, wf) = model(CI);
	assert_eq!(wf.name.as_deref(), Some("CI"));
	let events: Vec<&str> = wf.triggers.iter().map(|t| t.event.as_str()).collect();
	assert_eq!(events, ["push", "pull_request", "schedule", "schedule", "workflow_dispatch"]);
	assert_eq!(wf.triggers[0].branches, ["main", "release/**"]);
	assert_eq!(wf.triggers[0].paths, ["!docs/**"]);
	assert_eq!(wf.triggers[2].cron.as_deref(), Some("0 6 * * 1"));
	assert_eq!(wf.triggers[3].cron.as_deref(), Some("*/15 * * * *"));
	assert_eq!(wf.triggers[4].inputs, [Input {
		name:        "level".into(),
		description: Some("Log level".into()),
		required:    true,
		default:     Some("warning".into()),
		kind:        "choice".into(),
		options:     vec!["info".into(), "warning".into(), "debug".into()],
	}]);
	assert_eq!(wf.permissions, [
		("contents".into(), "read".into()),
		("id-token".into(), "write".into())
	]);
	assert_eq!(wf.secrets, ["DEPLOY_KEY", "NPM_TOKEN"]);
	assert_eq!(wf.vars, ["REGION"]);

	let ids: Vec<&str> = wf.jobs.iter().map(|j| j.id.as_str()).collect();
	assert_eq!(ids, ["lint", "build", "deploy", "call"]);
	let build = &wf.jobs[1];
	assert_eq!(build.needs, ["lint"]);
	assert_eq!(build.runs_on, ["${{ matrix.os }}"]);
	let m = build.matrix.as_ref().unwrap();
	assert_eq!(
		m.axes[0],
		("os".into(), vec!["ubuntu-latest".into(), "macos-14".into(), "windows-latest".into()])
	);
	assert_eq!(m.keys, ["os", "toolchain", "experimental"]);
	// 6 legs, 1 excluded, `experimental` joins the ubuntu legs, the arm
	// entry adds one.
	assert_eq!(m.legs, 6);
	assert!(!m.dynamic);
	assert_eq!(build.steps[1].id.as_deref(), Some("version"));
	assert_eq!(build.steps[2].shell.as_deref(), Some("bash"));
	assert_eq!(build.steps[2].condition.as_deref(), Some("${{ matrix.experimental }}"));
	let checkout = build.steps[0].uses.as_ref().unwrap();
	assert_eq!(
		(checkout.repo.as_str(), checkout.at.as_str(), checkout.path.as_deref()),
		("actions/checkout", "v4", None)
	);

	let deploy = &wf.jobs[2];
	assert_eq!(deploy.needs, ["build", "lint"]);
	assert_eq!(deploy.environment.as_deref(), Some("production"));
	assert_eq!(deploy.runs_on, ["self-hosted", "linux"]);
	assert_eq!(deploy.condition.as_deref(), Some("startsWith(github.ref, 'refs/tags/')"));
	let call = wf.jobs[3].uses.as_ref().unwrap();
	assert!(call.local);
	assert_eq!(call.path.as_deref(), Some("./.github/workflows/reusable.yml"));

	assert_eq!(wf.columns(), [vec![0], vec![1], vec![2, 3]]);
	assert_eq!(wf.runs_per_event(), 1 + 6 + 1 + 1);
}

#[test]
fn on_as_string_list_and_actions() {
	let (_, wf) = model("on: push\njobs: {}\n");
	assert_eq!(wf.triggers.len(), 1);
	assert_eq!(wf.triggers[0].event, "push");
	let (_, wf) = model("on: [push, pull_request]\n");
	assert_eq!(
		wf.triggers
			.iter()
			.map(|t| t.event.as_str())
			.collect::<Vec<_>>(),
		["push", "pull_request"]
	);
	let a = read::action("github/codeql-action/init@v3", NodeId::ROOT);
	assert_eq!(
		(a.repo.as_str(), a.path.as_deref(), a.at.as_str()),
		("github/codeql-action", Some("init"), "v3")
	);
	assert!(read::action("docker://alpine:3.20", NodeId::ROOT).docker);
}

#[test]
fn matrices() {
	let legs = |m: &str| {
		let text = format!("jobs:\n  a:\n    strategy:\n      matrix:\n{m}");
		let (_, wf) = model(&text);
		wf.jobs[0].matrix.clone().unwrap()
	};
	assert_eq!(legs("        a: [1, 2]\n        b: [x, y, z]\n").legs, 6);
	// include-only matrices: each entry is a leg
	let m =
		legs("        include:\n          - os: linux\n          - os: mac\n            arch: arm\n");
	assert_eq!((m.legs, m.keys), (2, vec!["os".into(), "arch".into()]));
	// an include that matches no leg adds one; exclude matches partially
	let m = legs(
		"        os: [a, b]\n        v: [1, 2]\n        exclude:\n          - os: a\n        \
		 include:\n          - os: c\n",
	);
	assert_eq!(m.legs, 3);
	let m = legs("        ${{ fromJSON(needs.plan.outputs.matrix) }}\n");
	assert!(m.dynamic);
	let m = legs("        os: ${{ fromJSON(inputs.oses) }}\n");
	assert!(m.dynamic);
	let text = "jobs:\n  a:\n    strategy:\n      matrix: ${{ fromJSON(x) }}\n    steps: []\n  \
	            b:\n    runs-on: x\n";
	assert_eq!(model(text).1.runs_per_event(), 2);
}

#[test]
fn columns_break_cycles() {
	let (_, wf) =
		model("jobs:\n  a:\n    needs: c\n  b:\n    needs: a\n  c:\n    needs: b\n  d: {}\n");
	let cols = wf.columns();
	assert_eq!(cols.iter().map(Vec::len).sum::<usize>(), 4);
	assert!(cols[0].contains(&3));
}

#[test]
fn cron_in_words() {
	let w = |e| cron_words(e).unwrap();
	assert_eq!(w("0 6 * * 1"), "Mondays 06:00 UTC");
	assert_eq!(w("*/15 * * * *"), "every 15 minutes");
	assert_eq!(w("30 3 * * *"), "daily 03:30 UTC");
	assert_eq!(w("0 9 * * 1-5"), "weekdays 09:00 UTC");
	assert_eq!(w("0 0 * * SAT,SUN"), "weekends 00:00 UTC");
	assert_eq!(w("0 6,18 * * *"), "daily 06:00 and 18:00 UTC");
	assert_eq!(w("0 0 1 * *"), "monthly on the 1st at 00:00 UTC");
	assert_eq!(w("0 0 1 1 *"), "yearly on Jan 1 at 00:00 UTC");
	assert_eq!(w("5 * * * *"), "every hour at :05");
	assert_eq!(w("0 */6 * * *"), "every 6 hours");
	assert_eq!(w("* * * * *"), "every minute");
	assert_eq!(w("*/30 * * * 1,3,5"), "every 30 minutes on Mondays, Wednesdays and Fridays");
	assert_eq!(w("*/10 9-17 * * 1-5"), "every 10 minutes, hours 9-17 UTC on weekdays");
	assert_eq!(w("0 12 15 * 0"), "on the 15th or Sundays at 12:00 UTC");
	assert_eq!(cron_words("0 6 * *"), None);
	assert_eq!(cron_words("61 * * * *"), None);
	assert_eq!(cron_words("0 0 * * MON-"), None);
}

#[test]
fn cron_next_times() {
	let at = |s: &str| s.parse::<Timestamp>().unwrap();
	let after = at("2026-12-10T10:20:30Z");
	assert_eq!(cron_next("0 6 * * 1", after, 3), [
		at("2026-12-14T06:00:00Z"),
		at("2026-12-21T06:00:00Z"),
		at("2026-12-28T06:00:00Z")
	]);
	assert_eq!(cron_next("*/15 * * * *", after, 2), [
		at("2026-12-10T10:30:00Z"),
		at("2026-12-10T10:45:00Z")
	]);
	assert_eq!(cron_next("0 0 29 2 *", after, 1), [at("2028-02-29T00:00:00Z")]);
	// day of month or day of week, when both are set
	assert_eq!(cron_next("0 12 15 * 0", after, 2), [
		at("2026-12-13T12:00:00Z"),
		at("2026-12-15T12:00:00Z")
	]);
	assert!(cron_next("0 0 31 2 *", after, 1).is_empty());
	assert!(cron_next("nope", after, 1).is_empty());
}

#[test]
fn if_conditions_in_words() {
	let w = |e| if_words(e).unwrap();
	assert_eq!(w("startsWith(github.ref, 'refs/tags/')"), "only on tags");
	assert_eq!(w("${{ github.event_name == 'push' }}"), "only on push");
	assert_eq!(w("github.ref == 'refs/heads/main'"), "only on main");
	assert_eq!(w("'main' == github.ref_name"), "only on main");
	assert_eq!(w("failure()"), "when a previous job failed");
	assert_eq!(w("!cancelled()"), "unless the run is cancelled");
	assert_eq!(
		w("github.event_name == 'push' && github.ref == 'refs/heads/main'"),
		"only on push and on main"
	);
	assert_eq!(
		w("!contains(github.event.head_commit.message, '[skip ci]')"),
		"unless the commit message has [skip ci]"
	);
	assert_eq!(
		w("contains(github.event.pull_request.labels.*.name, 'deploy')"),
		"when the pull request is labelled deploy"
	);
	assert_eq!(if_words("matrix.os == 'linux'"), None);
	assert_eq!(if_words("github.ref =="), None);
}

#[test]
fn deprecated_versions() {
	let dep = |t: &str| deprecated(&read::action(t, NodeId::ROOT));
	assert_eq!(dep("actions/upload-artifact@v3"), Some("v4"));
	assert_eq!(dep("actions/download-artifact@v2.1.0"), Some("v4"));
	assert_eq!(dep("actions/cache@v2"), Some("v4"));
	assert_eq!(dep("actions/cache/restore@v3"), Some("v4"));
	assert_eq!(dep("actions/checkout@v3"), Some("v4"));
	assert_eq!(dep("actions/setup-python@v4"), Some("v5"));
	assert_eq!(dep("actions/setup-go@v4.1"), Some("v5"));
	assert_eq!(dep("actions/setup-dotnet@v3"), Some("v4"));
	assert_eq!(dep("actions/setup-python@v5"), None);
	assert_eq!(dep("actions/checkout@v4"), None);
	assert_eq!(dep("actions/upload-artifact@v4"), None);
	assert_eq!(dep("actions/checkout@8e5e7e5"), None);
	assert_eq!(dep("someone/upload-artifact@v1"), None);
}

#[test]
fn clean_workflow_has_no_problems() {
	assert_eq!(problems(CI), [(
		"main".to_owned(),
		"`some/deployer` follows the `main` branch; pin a release or a commit".to_owned(),
		None
	)]);
}

#[test]
fn needs_problems() {
	let text = "jobs:\n  build:\n    runs-on: ubuntu-latest\n  test:\n    needs: [biuld]\n    \
	            runs-on: ubuntu-latest\n  a:\n    needs: b\n    runs-on: ubuntu-latest\n  b:\n    \
	            needs: [a]\n    runs-on: ubuntu-latest\n";
	assert_eq!(problems(text), [
		(
			"biuld".into(),
			"`test` needs `biuld`, which isn't a job; did you mean `build`?".into(),
			Some("build".into())
		),
		("a".into(), "needs go round in a cycle: a → b → a".into(), None),
	]);
	assert_eq!(
		problems(
			"jobs:\n  b:\n    needs: 'x'\n    runs-on: ubuntu-latest\n  y:\n    runs-on: \
			 ubuntu-latest\n"
		)[0]
			.2
			.as_deref(),
		Some("'y'")
	);
}

#[test]
fn step_and_action_problems() {
	let text = "jobs:
  build:
    runs-on: ubuntu-latst
    steps:
      - uses: actions/upload-artifact@v3
      - id: a
        run: |
          echo \"::set-output name=dir::$(pwd)\"
          echo ::save-state name=pid::$PID
      - id: a
        uses: docker://alpine
      - uses: ./local
      - uses: someone/tool@master
      - uses: actions/checkout@main
";
	let out = apply_fixes(text);
	assert_eq!(problems(text), [
		(
			"ubuntu-latst".into(),
			"`ubuntu-latst` isn't a GitHub-hosted runner label; did you mean `ubuntu-latest`?".into(),
			Some("ubuntu-latest".into())
		),
		(
			"v3".into(),
			"`actions/upload-artifact@v3` is deprecated: use v4 or newer".into(),
			Some("v4".into())
		),
		(
			"\"::set-output name=dir::$(pwd)\"".into(),
			"`::set-output` is deprecated; append to $GITHUB_OUTPUT instead".into(),
			Some("\"dir=$(pwd)\" >> \"$GITHUB_OUTPUT\"".into())
		),
		(
			"::save-state name=pid::$PID".into(),
			"`::save-state` is deprecated; append to $GITHUB_STATE instead".into(),
			Some("\"pid=$PID\" >> \"$GITHUB_STATE\"".into())
		),
		("a".into(), "step id `a` is already used in `build`".into(), None),
		(
			"master".into(),
			"`someone/tool` follows the `master` branch; pin a release or a commit".into(),
			None
		),
	]);
	assert!(out.contains("runs-on: ubuntu-latest\n"));
	assert!(out.contains("upload-artifact@v4\n"));
	assert!(out.contains("echo \"dir=$(pwd)\" >> \"$GITHUB_OUTPUT\"\n"));
	assert!(out.contains("echo \"pid=$PID\" >> \"$GITHUB_STATE\"\n"));
	assert!(problems("jobs:\n  a:\n    runs-on: [self-hosted, gpu-box]\n").is_empty());
	assert!(problems("jobs:\n  a:\n    runs-on:\n      group: big\n").is_empty());
}

/// `text` with every fix applied.
fn apply_fixes(text: &str) -> String {
	let (tree, wf) = model(text);
	let splices: Vec<crate::Splice> = lint(&wf, &tree, text)
		.into_iter()
		.filter_map(|p| Some(crate::Splice { range: p.span, text: p.fix?.0 }))
		.collect();
	crate::apply(text, &splices)
}

#[test]
fn expression_problems() {
	let text = "on: push
env:
  A: ${{ githb.sha }}
jobs:
  plan:
    runs-on: ubuntu-latest
    steps:
      - run: echo
  build:
    needs: plan
    runs-on: ubuntu-latest
    strategy:
      matrix:
        os: [a]
        include:
          - extra: 1
    outputs:
      v: ${{ steps.ver.outputs.v }}
    steps:
      - run: echo ${{ matrix.os }} ${{ matrix.extra }} ${{ matrix.toolchain }}
      - if: steps.ver.outputs.ok == 'true' && needs.plan.result == 'success' && needs.deploy.result
        run: echo
      - id: ver
        run: echo ${{ steps.ver.outputs.x }} ${{ steps.vre.outputs.x }}
      - run: echo ${{ fromJSON(needs.plan.outputs.x) }} ${{ toUpper('a') }} ${{ github.sha
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo ${{ matrix.os }} ${{ 'a' == }} ${{ \"x\" }}
";
	let got: Vec<(String, String)> = problems(text).into_iter().map(|(t, m, _)| (t, m)).collect();
	let want: Vec<(&str, &str)> = vec![
		("githb", "`githb` isn't a context; did you mean `github`?"),
		("toolchain", "matrix.toolchain isn't in `build`'s matrix"),
		("ver", "step `ver` runs after this one"),
		("deploy", "needs.deploy isn't in `build`'s needs"),
		("ver", "step `ver` can't read its own outputs"),
		("vre", "`build` has no step with id `vre` before this"),
		("toUpper", "`toUpper` isn't a function expressions have"),
		("${{", "`${{` isn't closed with `}}`"),
		("os", "`test` has no matrix"),
		("", "this expression doesn't parse: expected a value"),
		("\"", "this expression doesn't parse: strings take single quotes"),
	];
	assert_eq!(
		got,
		want
			.into_iter()
			.map(|(a, b)| (a.to_owned(), b.to_owned()))
			.collect::<Vec<_>>()
	);
}

#[test]
fn quoted_if_expression_spans() {
	for (text, recovered, expected) in [
		("if: \"é", true, Some("é")),
		("if: 'é", true, Some("é")),
		("if: \"", true, Some("")),
		("if: '", true, Some("")),
		("if: \"github.ref == 'x'", true, None),
		(r#"if: "github.ref == 'x\""#, true, Some(r#"'x\""#)),
		(r#"if: "github.ref == 'x\\""#, false, Some(r"'x\\")),
		("if: 'github.ref == ''", true, None),
		("if: 'github.ref == '''", false, None),
		("if: \"githb.ref\"", false, Some("githb")),
		("if: 'githb.ref'", false, Some("githb")),
	] {
		let tree = crate::parse(crate::Format::Yaml, text);
		assert_eq!(!tree.errors.is_empty(), recovered, "{text}");
		let workflow = Workflow::read(&tree);
		let problems = lint(&workflow, &tree, text);
		let spans: Vec<_> = problems.iter().map(|p| &text[p.span.clone()]).collect();
		assert_eq!(spans, expected.as_slice(), "{text}");
	}
}

#[test]
fn deeply_nested_conditions_point_at_the_excess_operator() {
	let condition = "(".repeat(25_000);
	let text = format!("if: {condition}");
	let tree = crate::parse(crate::Format::Yaml, &text);
	let workflow = Workflow::read(&tree);
	let problems = lint(&workflow, &tree, &text);
	assert_eq!(problems.len(), 1);
	assert_eq!(&text[problems[0].span.clone()], "(");
	assert!(problems[0].message.contains("nested too deeply"));
	assert_eq!(if_words(&condition), None);
}

#[test]
fn expression_depth_counts_chains_but_not_sibling_arguments() {
	for (prefix, suffix) in [
		("!", ""),
		("(", ")"),
		("f(", ")"),
		("a[", "]"),
		("", ".x"),
		("", "[0]"),
		("", "[*]"),
		("", "== a"),
	] {
		let s = format!("{}a{}", prefix.repeat(512), suffix.repeat(512));
		let (message, span) = expr::parse(&s).unwrap_err();
		assert!(message.contains("nested too deeply"), "{prefix} {suffix}");
		assert!(!span.is_empty());
	}
	for op in [" || ", " && "] {
		let flat = std::iter::repeat_n("github.actor == 'someone'", 512)
			.collect::<Vec<_>>()
			.join(op);
		let e = expr::parse(&flat).unwrap();
		let mut members = 0;
		e.walk(&mut |node| members += usize::from(node.member().is_some()));
		assert_eq!(members, 512);
	}
	let s = format!("format({}true)", "github.event.name, ".repeat(512));
	let e = expr::parse(&s).unwrap();
	let mut members = 0;
	e.walk(&mut |node| members += usize::from(node.member().is_some()));
	assert_eq!(members, 512);
}

#[test]
fn expression_parser() {
	let e = expr::parse("!(a.b[0].c || contains(x.*.y, 'it''s')) && 0x10 >= -1.5e2").unwrap();
	let mut members = Vec::new();
	e.walk(&mut |e| {
		if let Some((root, name, _)) = e.member() {
			members.push(format!("{root}.{name}"));
		}
	});
	assert_eq!(members, ["a.b", "x.*"]);
	assert!(expr::parse("a.").is_err());
	assert!(expr::parse("f(a,)").is_err());
	assert!(expr::parse("'open").is_err());
	let found: Vec<_> = expr::spans("a ${{ x }} b ${{ '}}' }} ${{ y").collect();
	assert_eq!(found, [Ok(5..8), Ok(16..22), Err(25)]);
}
