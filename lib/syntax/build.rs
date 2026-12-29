//! Compile the native grammars once, leaving contexts compressed until first
//! use.

use std::{env, path::PathBuf};

#[path = "src/builder.rs"]
mod builder;

fn main() {
	println!("cargo::rerun-if-changed=src/syntaxes");
	if env::var("CARGO_CFG_TARGET_FAMILY")
		.is_ok_and(|families| families.split(',').any(|family| family == "wasm"))
	{
		return;
	}
	let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("syntaxes.packdump");
	syntect::dumps::dump_to_uncompressed_file(&builder::build(), &out)
		.expect("writing the grammar dump");
}
