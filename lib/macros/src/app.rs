//! `#[app(…)]` on an app's boot function: the `stencil_window::App` impl on
//! every target; natively, for an app on the harness (the `harness` flag, or
//! any of its keys such as `world`) the `stencil_harness::Harness` impl, and
//! the binary's `main` (`stencil_harness::cli::run` on the harness, else
//! `stencil_window::cli::run`); on wasm32 the page's `mount`
//! (`stencil_window::web::mount`), which the app's web build re-exports.
//!
//! The packaging, launch and inspection keys (`icon`, `bundle`, `web_views`,
//! `value_flags`, `single_instance`, `argv`, `state`, `gpu_options`) and the
//! harness's apply natively only, so what they name may be native-only. On
//! the web the app boots through `web_boot` (an `async fn(Vec<String>) ->
//! Result<App, String>`) when given, which leaves the boot function
//! native-only; else through the boot function in `Mode::Window`. An
//! `extensions` or `plugins` entry may carry `#[cfg(…)]` to keep it to some
//! targets.
//!
//! `plugins = [stencil_effects::Effects, …]` names `stencil_ui::Plugin`
//! types: the generated `App::register_plugins` registers them in that
//! order, which the generated `App::boot` and `App::web_boot` call before
//! the boot function, and `App::install_plugins` installs them on each
//! `Document` `App::new_ui` makes.
//!
//! The expansion names the runtime and the harness through `crate = path`
//! (default `::stencil_window`) and `harness_crate = path` (default
//! `::stencil_harness`), for apps that reach them under another name.
//!
//! A boot function returning `Result<Document, String>` (any path ending in
//! a bare `Document`) makes the app the generated `Page`, a struct holding
//! that document (`ui`) whose `Doc` impl is the defaults: its `App::boot`
//! and `App::web_boot` install the plugins on the document the boot function
//! (or `web_boot`) returns, before its first frame.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
	Attribute, Expr, ExprLit, GenericArgument, ItemFn, Lit, LitStr, Meta, Path, PathArguments,
	ReturnType, Token, Type,
	parse::{ParseStream, Parser},
	punctuated::Punctuated,
	spanned::Spanned,
};

/// The attribute's `key = value` arguments.
#[derive(Default)]
struct Args {
	/// `name = "example"`.
	name:          Option<LitStr>,
	/// `world = World` (default: `stencil_harness::scenario::NoWorld`).
	world:         Option<Path>,
	/// `window = options` (a `fn() -> WindowOptions`).
	window:        Option<Path>,
	/// `help = HELP` (a `stencil_harness::Help`).
	help:          Option<Expr>,
	/// `value_flags = ["--repo"]`.
	value_flags:   Option<Expr>,
	/// `default_shots = ["graph", …]`.
	default_shots: Option<Expr>,
	/// `appearances = [false, true]`.
	appearances:   Option<Expr>,
	/// `timeout = 600` (seconds).
	timeout:       Option<Expr>,
	/// `goldens = "goldens"` (relative to the crate's manifest directory).
	goldens:       Option<LitStr>,
	/// `argv = rewrite` (a `fn(Vec<String>) -> Vec<String>`).
	argv:          Option<Path>,
	/// `companions = Card::companions` (a `fn(&mut App) -> Vec<Companion>`).
	companions:    Option<Path>,
	/// `extensions = [stencil_kit::chrome::Chrome, Devtools::new()]` (`Default`
	/// types or values implementing `stencil_window::Extension`, built for
	/// every document).
	extensions:    Option<Vec<Entry>>,
	/// `plugins = [stencil_effects::Effects]` (types implementing
	/// `stencil_ui::Plugin`, in registration order).
	plugins:       Option<Vec<Entry>>,
	/// `web_boot = crate::web::boot` (an `async fn(Vec<String>) ->
	/// Result<App, String>`).
	web_boot:      Option<Path>,
	/// `state = Example::state` (a `fn(&mut App) -> serde_json::Value`).
	state:         Option<Path>,
	/// `gpu_options = crate::gpu::options` (a `fn() -> GpuOptions`).
	gpu_options:   Option<Path>,
	/// `trace = crate::trace` (a `fn(TraceConfig<'_>) -> TraceConfig<'_>`).
	trace:         Option<Path>,
	/// `control_sources = [crate::ctl::PANE]` (`control::Source` values).
	sources:       Option<Vec<Expr>>,
	/// `id = "com.example.app"` (required).
	id:            Option<LitStr>,
	/// `display_name = "Example"`.
	display_name:  Option<LitStr>,
	/// `bundle = crate::BUNDLE` (a `stencil_window::BundleConfig`).
	bundle:        Option<Expr>,
	/// `web_views = crate::WEB_VIEWS` (a `stencil_window::WebViewPolicy`).
	web_views:     Option<Expr>,
	/// `icon = "../assets/icon/app"` (relative to the invoking file).
	icon:          Option<LitStr>,
	/// The bare `single_instance` flag.
	single:        bool,
	/// The bare `harness` flag.
	harness:       bool,
	/// `crate = path`: the runtime crate (default `::stencil_window`).
	krate:         Option<Path>,
	/// `harness_crate = path`: the harness crate (default
	/// `::stencil_harness`).
	harness_crate: Option<Path>,
}

/// An `extensions` entry: its attributes (`#[cfg(…)]`, keeping it to some
/// targets), then the `Default` type or the value.
struct Entry {
	/// The entry's attributes.
	attrs: Vec<Attribute>,
	/// The type or value.
	value: Expr,
}

/// Parses an [`Entry`]: outer attributes, then the expression.
fn parse_entry(input: ParseStream<'_>) -> syn::Result<Entry> {
	Ok(Entry { attrs: input.call(Attribute::parse_outer)?, value: input.parse()? })
}

/// An `extensions` entry from a list element (whose attributes syn kept on
/// the expression).
fn entry(expr: &Expr) -> syn::Result<Entry> {
	parse_entry.parse2(quote!(#expr))
}

/// Pixel sizes of the PNG renders an `icon` provides.
const ICON_PNG_SIZES: [u32; 8] = [16, 32, 48, 64, 128, 256, 512, 1024];

/// The files of `icon = "<dir>/<stem>"`, relative to the invoking file:
/// `<dir>/<stem>.icns`, `<dir>/<stem>.ico` and `<dir>/png/<stem>-<px>.png`
/// for every [`ICON_PNG_SIZES`].
struct IconFiles {
	/// macOS icon family.
	icns: String,
	/// Windows icon.
	ico:  String,
	/// PNG renders by pixel size, ascending.
	png:  Vec<(u32, String)>,
}

impl IconFiles {
	/// The files of `prefix`; `None` when it names no file (empty, absolute
	/// or ending in `/`).
	fn new(prefix: &str) -> Option<Self> {
		let (dir, stem) = prefix.rsplit_once('/').unwrap_or(("", prefix));
		if stem.is_empty() || prefix.starts_with('/') {
			return None;
		}
		let png_dir = if dir.is_empty() {
			String::from("png")
		} else {
			format!("{dir}/png")
		};
		Some(Self {
			icns: format!("{prefix}.icns"),
			ico:  format!("{prefix}.ico"),
			png:  ICON_PNG_SIZES
				.iter()
				.map(|&px| (px, format!("{png_dir}/{stem}-{px}.png")))
				.collect(),
		})
	}
}

/// A path value (`key = some::path`).
fn path(expr: Expr) -> syn::Result<Path> {
	match expr {
		Expr::Path(p) => Ok(p.path),
		other => Err(syn::Error::new(other.span(), "expected a path")),
	}
}

/// A list value (`key = [a::B, c()]`).
fn list(expr: Expr) -> syn::Result<Vec<Expr>> {
	match expr {
		Expr::Array(array) => Ok(array.elems.into_iter().collect()),
		other => Err(syn::Error::new(other.span(), "expected a list `[A, B]`")),
	}
}

/// A string literal value.
fn string(expr: Expr) -> syn::Result<LitStr> {
	match expr {
		Expr::Lit(ExprLit { lit: Lit::Str(s), .. }) => Ok(s),
		other => Err(syn::Error::new(other.span(), "expected a string literal")),
	}
}

impl Args {
	/// Parses `key = value, …` and bare flags.
	fn parse(attr: TokenStream) -> syn::Result<Self> {
		let mut args = Self::default();
		for meta in Punctuated::<Meta, Token![,]>::parse_terminated.parse2(attr)? {
			let nv = match meta {
				Meta::Path(flag) if flag.is_ident("single_instance") => {
					args.single = true;
					continue;
				},
				Meta::Path(flag) if flag.is_ident("harness") => {
					args.harness = true;
					continue;
				},
				Meta::NameValue(nv) if nv.path.is_ident("single_instance") => {
					return Err(syn::Error::new(
						nv.span(),
						"`single_instance` is a flag (the lock uses `id`): write `single_instance`",
					));
				},
				Meta::NameValue(nv) => nv,
				other => {
					return Err(syn::Error::new(
						other.span(),
						"expected `key = value` or the `single_instance` or `harness` flag",
					));
				},
			};
			let key = nv.path.get_ident().map_or_default(ToString::to_string);
			let value = nv.value;
			match key.as_str() {
				"name" => args.name = Some(string(value)?),
				"world" => args.world = Some(path(value)?),
				"window" => args.window = Some(path(value)?),
				"help" => args.help = Some(value),
				"value_flags" => args.value_flags = Some(value),
				"default_shots" => args.default_shots = Some(value),
				"appearances" => args.appearances = Some(value),
				"timeout" => args.timeout = Some(value),
				"goldens" => args.goldens = Some(string(value)?),
				"argv" => args.argv = Some(path(value)?),
				"companions" => args.companions = Some(path(value)?),
				"extensions" => {
					let entries = list(value)?.iter().map(entry).collect::<syn::Result<_>>()?;
					args.extensions = Some(entries);
				},
				"plugins" => {
					let entries: Vec<Entry> =
						list(value)?.iter().map(entry).collect::<syn::Result<_>>()?;
					if let Some(bad) = entries.iter().find(|e| !matches!(e.value, Expr::Path(_))) {
						return Err(syn::Error::new(bad.value.span(), "expected a plugin type"));
					}
					args.plugins = Some(entries);
				},
				"web_boot" => args.web_boot = Some(path(value)?),
				"state" => args.state = Some(path(value)?),
				"gpu_options" => args.gpu_options = Some(path(value)?),
				"trace" => args.trace = Some(path(value)?),
				"control_sources" => args.sources = Some(list(value)?),
				"id" => args.id = Some(string(value)?),
				"display_name" => args.display_name = Some(string(value)?),
				"bundle" => args.bundle = Some(value),
				"web_views" => args.web_views = Some(value),
				"crate" => args.krate = Some(path(value)?),
				"harness_crate" => args.harness_crate = Some(path(value)?),
				"icon" => {
					let icon = string(value)?;
					if IconFiles::new(&icon.value()).is_none() {
						return Err(syn::Error::new(
							icon.span(),
							"expected the icon files' path prefix relative to this file \
							 (`../assets/icon/app`)",
						));
					}
					args.icon = Some(icon);
				},
				_ => {
					return Err(syn::Error::new(
						nv.path.span(),
						"unknown key; expected name, id, display_name, icon, bundle, web_views, world, \
						 window, help, value_flags, default_shots, appearances, timeout, goldens, argv, \
						 companions, extensions, plugins, web_boot, state, gpu_options, trace, \
						 control_sources, crate, harness_crate, single_instance or harness",
					));
				},
			}
		}
		Ok(args)
	}

	/// Whether the app runs on the harness: the `harness` flag, or any of
	/// the harness's keys.
	const fn on_harness(&self) -> bool {
		self.harness
			|| self.world.is_some()
			|| self.help.is_some()
			|| self.default_shots.is_some()
			|| self.appearances.is_some()
			|| self.timeout.is_some()
			|| self.goldens.is_some()
			|| self.companions.is_some()
			|| self.sources.is_some()
	}
}

/// `T` of a `-> Result<T, String>` boot function.
fn app_type(item: &ItemFn) -> syn::Result<Type> {
	let fail = || {
		syn::Error::new(
			item.sig.output.span(),
			"the boot function must return `Result<App, String>` or `Result<Document, String>`",
		)
	};
	let ReturnType::Type(_, ty) = &item.sig.output else {
		return Err(fail());
	};
	let Type::Path(tp) = &**ty else {
		return Err(fail());
	};
	let last = tp.path.segments.last().ok_or_else(fail)?;
	let PathArguments::AngleBracketed(generics) = &last.arguments else {
		return Err(fail());
	};
	match generics.args.first() {
		Some(GenericArgument::Type(app)) if last.ident == "Result" => Ok(app.clone()),
		_ => Err(fail()),
	}
}

/// Whether the boot function returns the document itself: a path ending in
/// a bare `Document`.
fn is_document(ty: &Type) -> bool {
	let Type::Path(tp) = ty else {
		return false;
	};
	tp.qself.is_none()
		&& tp
			.path
			.segments
			.last()
			.is_some_and(|last| last.ident == "Document" && last.arguments.is_empty())
}

/// Expands `#[app(attr)] item`.
pub fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
	let args = Args::parse(attr)?;
	let item: ItemFn = syn::parse2(item)?;
	let returned = app_type(&item)?;
	let page = is_document(&returned);
	let app = if page {
		quote!(Page)
	} else {
		quote!(#returned)
	};
	let boot = &item.sig.ident;
	let missing =
		|what: &str| syn::Error::new(item.sig.ident.span(), format!("#[app] needs `{what} = …`"));
	let on_harness = args.on_harness();
	let name = args.name.ok_or_else(|| missing("name"))?;
	let id = args.id.ok_or_else(|| missing("id"))?;
	let window = args.window.ok_or_else(|| missing("window"))?;
	let rt = args
		.krate
		.map_or_else(|| quote!(::stencil_window), |path| quote!(#path));
	let hx = args
		.harness_crate
		.map_or_else(|| quote!(::stencil_harness), |path| quote!(#path));
	// What only native targets compile (the harness, the command line,
	// packaging and launch), and what only the web does.
	let native = quote!(#[cfg(not(target_arch = "wasm32"))]);
	let web = quote!(#[cfg(target_arch = "wasm32")]);
	let world = args
		.world
		.map_or_else(|| quote!(#hx::scenario::NoWorld<Self>), |world| quote!(#world));
	let help = args.help.map(|v| quote!(const HELP: #hx::Help = #v;));
	let value_flags = args
		.value_flags
		.map(|v| quote!(#native const VALUE_FLAGS: &'static [&'static str] = &#v;));
	let default_shots = args
		.default_shots
		.map(|v| quote!(const DEFAULT_SHOTS: &'static [&'static str] = &#v;));
	let appearances = args
		.appearances
		.map(|v| quote!(const APPEARANCES: &'static [bool] = &#v;));
	let timeout = args.timeout.map(
		|v| quote!(const TIMEOUT: ::std::time::Duration = ::std::time::Duration::from_secs(#v);),
	);
	let single = args.single.then(|| {
		quote!(
			#native
			const SINGLE_INSTANCE: bool = true;
		)
	});
	let display_name = args
		.display_name
		.map(|name| quote!(const DISPLAY_NAME: &'static str = #name;));
	let bundle = args
		.bundle
		.map(|v| quote!(#native const BUNDLE: #rt::BundleConfig = #v;));
	let web_views = args
		.web_views
		.map(|v| quote!(#native const WEB_VIEWS: ::std::option::Option<#rt::WebViewPolicy> = ::std::option::Option::Some(#v);));
	let icon = args.icon.and_then(|prefix| {
		let files = IconFiles::new(&prefix.value())?;
		// Relative to the invoking file: an absolute path would tie the build to
		// its checkout, and compiler caches could not share it.
		let include = |file: &str| {
			let file = LitStr::new(file, prefix.span());
			quote!(::std::include_bytes!(#file))
		};
		let (icns, ico) = (include(&files.icns), include(&files.ico));
		let png = files.png.iter().map(|(px, file)| {
			let bytes = include(file);
			quote!((#px, #bytes))
		});
		// Each target embeds only the encodings its platform reads: the
		// `.icns` on macOS (bundle, Dock), the `.ico` on Windows, the PNGs
		// elsewhere but Apple's (iOS icons come from its asset catalog).
		Some(quote! {
			#native
			const ICON: ::std::option::Option<&'static #rt::AppIcon> = {
				#[cfg(target_os = "macos")]
				const ICNS: &[u8] = #icns;
				#[cfg(not(target_os = "macos"))]
				const ICNS: &[u8] = &[];
				#[cfg(windows)]
				const ICO: &[u8] = #ico;
				#[cfg(not(windows))]
				const ICO: &[u8] = &[];
				#[cfg(not(any(target_os = "macos", target_os = "ios")))]
				const PNG: &[(u32, &[u8])] = &[#(#png),*];
				#[cfg(any(target_os = "macos", target_os = "ios"))]
				const PNG: &[(u32, &[u8])] = &[];
				static ICON: #rt::AppIcon = #rt::AppIcon { png: PNG, icns: ICNS, ico: ICO };
				::std::option::Option::Some(&ICON)
			};
		})
	});
	let goldens = args.goldens.map(|dir| {
		quote! {
			fn goldens() -> ::std::io::Result<::std::option::Option<::std::path::PathBuf>> {
				::std::result::Result::Ok(::std::option::Option::Some(
					#hx::fixture_root!()?.join(#dir),
				))
			}
		}
	});
	let argv = args.argv.map(|f| {
		quote! {
			#native
			fn argv(args: ::std::vec::Vec<::std::string::String>) -> ::std::vec::Vec<::std::string::String> {
				#f(args)
			}
		}
	});
	let companions = args.companions.map(|f| {
		quote! {
			fn companions(&mut self) -> ::std::vec::Vec<#hx::Companion> {
				#f(self)
			}
		}
	});
	let extensions = args.extensions.map(|list| {
		// A path names a `Default` type; any other expression is the value.
		// Each is a statement of its own, so its `#[cfg(…)]` applies.
		let entries = list.iter().map(|Entry { attrs, value }| {
			let value = match value {
				Expr::Path(ty) => quote!(<#ty as ::std::default::Default>::default()),
				value => quote!(#value),
			};
			quote!(#(#attrs)* let extensions = extensions.with(#value);)
		});
		quote! {
			fn extensions<D: #rt::Doc>() -> #rt::Extensions<D> {
				let extensions = #rt::Extensions::default();
				#(#entries)*
				extensions
			}
		}
	});
	let plugins = args.plugins.map(|list| {
		// Each call is a statement of its own, so its `#[cfg(…)]` applies.
		let register = list
			.iter()
			.map(|Entry { attrs, value }| quote!(#(#attrs)* <#value as #rt::Plugin>::register();));
		let install = list
			.iter()
			.map(|Entry { attrs, value }| quote!(#(#attrs)* <#value as #rt::Plugin>::install(doc);));
		quote! {
			fn register_plugins() {
				#(#register)*
			}

			fn install_plugins(doc: &mut #rt::prelude::Document) {
				#(#install)*
			}
		}
	});
	let control_sources = args.sources.map(
		|sources| quote!(const CONTROL_SOURCES: &'static [#hx::control::Source] = &[#(#sources),*];),
	);
	let state = args.state.map(|f| {
		quote! {
			#native
			fn state(&mut self) -> #rt::Json {
				#f(self)
			}
		}
	});
	let gpu_options = args.gpu_options.map(|f| {
		quote! {
			#native
			fn gpu_options() -> #rt::GpuOptions {
				#f()
			}
		}
	});
	let trace = args.trace.map(|f| {
		quote! {
			fn trace(config: #rt::TraceConfig<'_>) -> #rt::TraceConfig<'_> {
				#f(config)
			}
		}
	});
	// The app the boot function's result makes: itself, or the `Page`
	// holding the document, its plugins installed before the first frame.
	let into_app = |booted: TokenStream| {
		if page {
			quote! {
				let mut ui = #booted?;
				<Self as #rt::App>::install_plugins(&mut ui);
				::std::result::Result::Ok(Self { ui })
			}
		} else {
			booted
		}
	};
	// The web boot: `web_boot`, which leaves the boot function native-only,
	// else the boot function in a window.
	let (item_cfg, web_boot) = match (&args.web_boot, page) {
		(Some(f), false) => (native.clone(), quote!(#f(args))),
		(Some(f), true) => {
			let body = into_app(quote!(#f(args).await));
			(native.clone(), quote!(async move { #body }))
		},
		(None, _) => {
			let body = into_app(quote!(#boot(&args, #rt::Mode::Window)));
			(TokenStream::new(), quote!(async move { #body }))
		},
	};
	let native_boot = into_app(quote!(#boot(args, mode)));
	// Plugins register before the boot function runs, whoever boots.
	let register = quote!(<Self as #rt::App>::register_plugins(););
	let vis = &item.vis;
	let page_type = page.then(|| {
		quote! {
			/// The app: the document its boot function returns, with the
			/// default `Doc` hooks.
			#vis struct Page {
				/// The window's document.
				pub ui: #rt::prelude::Document,
			}

			impl #rt::Doc for Page {
				fn ui(&mut self) -> &mut #rt::prelude::Document {
					&mut self.ui
				}
			}
		}
	});
	let main = format_ident!("main");
	let mount = format_ident!("mount");
	let (harness, cli) = if on_harness {
		let harness = quote! {
			#native
			impl #hx::Harness for #app {
				#help
				#default_shots
				#appearances
				#timeout
				#control_sources

				type World = #world;

				#goldens
				#companions
			}
		};
		(harness, quote!(#hx::cli))
	} else {
		(TokenStream::new(), quote!(#rt::cli))
	};
	Ok(quote! {
		#item_cfg
		#item

		#page_type

		impl #rt::App for #app {
			const NAME: &'static str = #name;
			const ID: &'static str = #id;
			#display_name
			#icon
			#bundle
			#web_views
			#value_flags
			#single

			fn window() -> #rt::WindowOptions {
				#window()
			}

			#native
			fn boot(
				args: &[::std::string::String],
				mode: #rt::Mode,
			) -> ::std::result::Result<Self, ::std::string::String> {
				#register
				#native_boot
			}

			#web
			#[allow(
				clippy::future_not_send,
				reason = "a web boot may hold JS objects of the page's thread; not every one does"
			)]
			fn web_boot(
				args: ::std::vec::Vec<::std::string::String>,
			) -> impl ::std::future::Future<
				Output = ::std::result::Result<Self, ::std::string::String>,
			> {
				#register
				#web_boot
			}

			#argv
			#extensions
			#plugins
			#state
			#gpu_options
			#trace
		}

		#harness

		/// The app binary's entry point: its command line
		/// (`stencil_window::cli`, or `stencil_harness::cli` on the harness);
		/// the binary's `main.rs` imports it.
		#native
		#vis fn #main() -> ::std::process::ExitCode {
			#cli::run::<#app>()
		}

		/// The app's web entry point, exported to the page as `mount(canvas,
		/// args)`: the app on `canvas`, booted from `args`
		/// (`stencil_window::web::mount`); the app's web build re-exports it.
		///
		/// # Errors
		/// No WebGPU, or the app does not boot.
		#web
		#[#rt::web::wasm_bindgen::prelude::wasm_bindgen(
			wasm_bindgen = #rt::web::wasm_bindgen,
			wasm_bindgen_futures = #rt::web::wasm_bindgen_futures
		)]
		#[allow(clippy::future_not_send, reason = "WebGPU handles are JS objects of the page's thread")]
		#vis async fn #mount(
			canvas: #rt::web::HtmlCanvasElement,
			args: ::std::vec::Vec<::std::string::String>,
		) -> ::std::result::Result<
			#rt::web::Mounted,
			#rt::web::wasm_bindgen::JsError,
		> {
			#rt::web::mount::<#app>(canvas, args).await
		}
	})
}

#[cfg(test)]
mod tests {
	use quote::quote;

	use super::*;

	#[track_caller]
	fn parse_error(attr: TokenStream) -> String {
		Args::parse(attr)
			.err()
			.expect("the options should be rejected")
			.to_string()
	}

	#[test]
	fn identity_options_and_the_single_instance_flag_parse() {
		let args = Args::parse(quote! {
			name = "example", id = "com.example.app", display_name = "Example",
			single_instance, bundle = crate::BUNDLE, web_views = crate::WEB_VIEWS
		})
		.expect("the options should parse");
		assert_eq!(args.name.map(|s| s.value()).as_deref(), Some("example"));
		assert_eq!(args.id.map(|s| s.value()).as_deref(), Some("com.example.app"));
		assert_eq!(args.display_name.map(|s| s.value()).as_deref(), Some("Example"));
		assert!(args.single);
		let bundle = args.bundle.expect("bundle should be an expression");
		assert_eq!(quote!(#bundle).to_string(), quote!(crate::BUNDLE).to_string());
		let web_views = args.web_views.expect("web_views should be an expression");
		assert_eq!(quote!(#web_views).to_string(), quote!(crate::WEB_VIEWS).to_string());

		let plain = Args::parse(quote!(name = "example")).expect("the options should parse");
		assert!(!plain.single && plain.id.is_none() && plain.bundle.is_none());
	}

	#[test]
	fn extensions_and_control_sources_are_lists_of_expressions() {
		let args = Args::parse(quote! {
			extensions = [stencil_kit::chrome::Chrome, stencil_devtools::Devtools::new().shortcut(false)],
			control_sources = [crate::ctl::PANE]
		})
		.expect("the options should parse");
		let extensions = args.extensions.expect("extensions");
		let values = extensions.iter().map(|entry| &entry.value);
		let expected =
			quote!(stencil_kit::chrome::Chrome, stencil_devtools::Devtools::new().shortcut(false));
		assert_eq!(quote!(#(#values),*).to_string(), expected.to_string());
		assert!(extensions.iter().all(|entry| entry.attrs.is_empty()));
		let sources = args.sources.expect("control sources");
		assert_eq!(quote!(#(#sources),*).to_string(), quote!(crate::ctl::PANE).to_string());
		assert_eq!(parse_error(quote!(extensions = Chrome)), "expected a list `[A, B]`");
		assert_eq!(parse_error(quote!(control_sources = PANE)), "expected a list `[A, B]`");
		assert!(parse_error(quote!(ctl_channel = channel)).starts_with("unknown key"));
	}

	#[test]
	fn the_world_defaults_to_no_world_and_extensions_build_types_or_take_values() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let attr = quote! {
			name = "example", id = "com.example.app", window = options,
			extensions = [stencil_kit::chrome::Chrome, stencil_devtools::Devtools::new().shortcut(false)],
			control_sources = [crate::ctl::PANE]
		};
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		for part in [
			quote!(impl ::stencil_harness::Harness for Example),
			quote!(
				type World = ::stencil_harness::scenario::NoWorld<Self>;
			),
			quote!(.with(<stencil_kit::chrome::Chrome as ::std::default::Default>::default())),
			quote!(.with(stencil_devtools::Devtools::new().shortcut(false))),
			quote!(
				const CONTROL_SOURCES: &'static [::stencil_harness::control::Source] =
					&[crate::ctl::PANE];
			),
			quote!(::stencil_harness::cli::run::<Example>()),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}
	}

	#[test]
	fn extension_attributes_and_native_parts_keep_to_their_targets() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let attr = quote! {
			name = "example", id = "com.example.app", window = options, harness,
			extensions = [
				stencil_kit::chrome::Chrome,
				#[cfg(not(target_arch = "wasm32"))] stencil_devtools::Devtools::new().shortcut(false)
			]
		};
		let out = expand(attr, item.clone())
			.expect("the app should expand")
			.to_string();
		let native = quote!(#[cfg(not(target_arch = "wasm32"))]);
		let web = quote!(#[cfg(target_arch = "wasm32")]);
		for part in [
			quote!(#native let extensions = extensions.with(stencil_devtools::Devtools::new().shortcut(false));),
			quote!(#native impl ::stencil_harness::Harness for Example),
			quote!(#native fn main() -> ::std::process::ExitCode),
			quote!(async move { boot(&args, ::stencil_window::Mode::Window) }),
			quote!(::stencil_window::web::mount::<Example>(canvas, args).await),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}
		assert!(out.contains(&web.to_string()), "a web entry in {out}");
		// The boot function itself (`fn boot (_ : …`), not the impl's `boot`.
		let gated_boot = format!("{native} fn boot (_ :");
		assert!(!out.contains(&gated_boot), "{out}");

		let attr =
			quote!(name = "example", id = "com.example.app", window = options, web_boot = web::boot);
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		assert!(out.contains(&gated_boot), "{gated_boot} in {out}");
		let web_boot = quote!(web::boot(args)).to_string();
		assert!(out.contains(&web_boot), "{web_boot} in {out}");
	}

	#[test]
	fn an_app_off_the_harness_gets_the_runtimes_command_line_alone() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let plain = quote!(name = "example", id = "com.example.app", window = options);
		let out = expand(plain, item.clone())
			.expect("the app should expand")
			.to_string();
		let harness = quote!(::stencil_harness).to_string();
		assert!(!out.contains(&harness), "no harness in {out}");
		let run = quote!(::stencil_window::cli::run::<Example>()).to_string();
		assert!(out.contains(&run), "{run} in {out}");

		let flagged = quote!(name = "example", id = "com.example.app", window = options, harness);
		let out = expand(flagged, item)
			.expect("the app should expand")
			.to_string();
		for part in [
			quote!(impl ::stencil_harness::Harness for Example),
			quote!(::stencil_harness::cli::run::<Example>()),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}
	}

	#[test]
	fn crate_keys_name_the_runtime_and_the_harness() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let attr = quote! {
			name = "example", id = "com.example.app", window = options, harness,
			crate = my::rt, harness_crate = my::hx
		};
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		for part in [
			quote!(impl my::rt::App for Example),
			quote!(impl my::hx::Harness for Example),
			quote!(my::hx::cli::run::<Example>()),
			quote!(canvas: my::rt::web::HtmlCanvasElement),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}
		assert!(!out.contains(":: stencil_window") && !out.contains(":: stencil_harness"), "{out}");
	}

	#[test]
	fn plugins_register_in_order_before_boot_and_install_on_the_ui() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let attr = quote! {
			name = "example", id = "com.example.app", window = options,
			plugins = [fx::Effects, #[cfg(not(target_arch = "wasm32"))] md::Markdown]
		};
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		let native = quote!(#[cfg(not(target_arch = "wasm32"))]);
		for part in [
			quote!(
				fn register_plugins() {
					<fx::Effects as ::stencil_window::Plugin>::register();
					#native <md::Markdown as ::stencil_window::Plugin>::register();
				}
			),
			quote!(<md::Markdown as ::stencil_window::Plugin>::install(doc);),
			quote!(<Self as ::stencil_window::App>::register_plugins(); boot(args, mode)),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}
		assert_eq!(parse_error(quote!(plugins = [fx::Effects::new()])), "expected a plugin type");
	}

	#[test]
	fn a_boot_function_returning_the_document_makes_the_app_a_page_holding_it() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<stencil_ui::Document, String> {
				Ok(Document::new())
			}
		);
		let attr = quote!(name = "example", id = "com.example.app", window = options, harness);
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		let install = quote!(
			let mut ui = boot(args, mode)?;
			<Self as ::stencil_window::App>::install_plugins(&mut ui);
			::std::result::Result::Ok(Self { ui })
		);
		for part in [
			quote!(struct Page { #[doc = r" The window's document."] pub ui: ::stencil_window::prelude::Document, }),
			quote!(impl ::stencil_window::Doc for Page),
			quote!(impl ::stencil_window::App for Page),
			quote!(impl ::stencil_harness::Harness for Page),
			quote!(<Self as ::stencil_window::App>::register_plugins(); #install),
			quote!(::stencil_harness::cli::run::<Page>()),
		] {
			let part = part.to_string();
			assert!(out.contains(&part), "{part} in {out}");
		}

		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Document, String> {
				Ok(Document::new())
			}
		);
		let attr =
			quote!(name = "example", id = "com.example.app", window = options, web_boot = web::boot);
		let out = expand(attr, item)
			.expect("the app should expand")
			.to_string();
		let web_boot = quote!(async move {
			let mut ui = web::boot(args).await?;
		})
		.to_string();
		let web_boot = web_boot.trim_end_matches('}').trim_end();
		assert!(out.contains(web_boot), "{web_boot} in {out}");
		assert!(!out.contains("Harness"), "{out}");
	}

	#[test]
	fn the_old_single_instance_id_and_other_flags_are_rejected() {
		assert_eq!(
			parse_error(quote!(single_instance = "com.example.app")),
			"`single_instance` is a flag (the lock uses `id`): write `single_instance`"
		);
		assert_eq!(
			parse_error(quote!(headless)),
			"expected `key = value` or the `single_instance` or `harness` flag"
		);
		assert_eq!(parse_error(quote!(id = so::stencil)), "expected a string literal");
		assert!(parse_error(quote!(bundle_id = "x")).starts_with("unknown key"));
		for old in [quote!(usage = []), quote!(agents = []), quote!(associations = f)] {
			assert!(parse_error(old).starts_with("unknown key"));
		}
	}

	#[test]
	fn an_icon_prefix_names_the_icns_the_ico_and_the_png_renders() {
		let files = IconFiles::new("../assets/icon/app").expect("a prefix with a stem");
		assert_eq!(files.icns, "../assets/icon/app.icns");
		assert_eq!(files.ico, "../assets/icon/app.ico");
		assert_eq!(files.png.first(), Some(&(16, String::from("../assets/icon/png/app-16.png"))));
		assert_eq!(files.png.last(), Some(&(1024, String::from("../assets/icon/png/app-1024.png"))));
		let bare = IconFiles::new("app").expect("a bare stem");
		assert_eq!(bare.png[0].1, "png/app-16.png");

		let rejected =
			"expected the icon files' path prefix relative to this file (`../assets/icon/app`)";
		assert_eq!(parse_error(quote!(icon = "../assets/icon/")), rejected);
		assert_eq!(parse_error(quote!(icon = "/abs/app")), rejected);
		assert_eq!(parse_error(quote!(icon = "")), rejected);
	}

	#[test]
	fn web_views_policy_expands_only_when_declared() {
		let item = quote!(
			fn boot(_: &[String], _: Mode) -> Result<Example, String> {
				Ok(Example)
			}
		);
		let with = expand(
			quote!(
				name = "example",
				id = "com.example.app",
				window = options,
				web_views = crate::WEB_VIEWS
			),
			item.clone(),
		)
		.expect("app with web_views should expand")
		.to_string();
		let expected = quote!(
			const WEB_VIEWS: ::std::option::Option<::stencil_window::WebViewPolicy> =
				::std::option::Option::Some(crate::WEB_VIEWS);
		)
		.to_string();
		assert!(with.contains(&expected), "{expected} in {with}");

		let without =
			expand(quote!(name = "example", id = "com.example.app", window = options), item)
				.expect("app without web_views should expand")
				.to_string();
		assert!(!without.contains("WEB_VIEWS"), "unexpected WEB_VIEWS override in {without}");
	}
}
