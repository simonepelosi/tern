//! This integration test uses its own process because init installs a global
//! subscriber once.

#![cfg(native)]

use stencil_trace::{Config, init, ring};

#[test]
fn repeated_init_logs_only_the_literal_target_prefix() {
	let prefix = format!("STENCIL_TRACE_TEST_MALFORMED_{}", std::process::id());
	assert!(std::env::var_os(format!("{prefix}_LOG")).is_none());
	let config = Config::new("App", "app")
		.with_targets(&["app=debug"])
		.with_env_prefix(&prefix)
		.without_file()
		.without_stderr();
	init(config);
	init(config);

	let before = ring::last();
	tracing::info!(target: "app=debug::net", "literal_target_probe");
	tracing::info!(target: "app::net", "literal_target_probe");
	let targets: Vec<_> = ring::recent(before)
		.into_iter()
		.filter(|r| r.message == "literal_target_probe")
		.map(|r| r.target)
		.collect();
	assert_eq!(targets, ["app=debug::net"]);
}
