//! Proc macros for the retained UI (`ui!(retain ...)` / `ui!(patch ...)`),
//! apps (`#[app]`), command grammars (`#[derive(Grammar)]`), widget props
//! (`#[derive(Props)]`), settings structs declared once per setting
//! (`#[settings]`, re-exported by `stencil_settings`) and keymap actions
//! declared once per action (`#[keymap]`).
//!
//! `stencil_ui::ui!` (which forwards to [`ui_impl!`] with its `$crate`)
//! lowers HTML-like markup into retained patch calls on `stencil_ui::Document`:
//!
//! ```ignore
//! let root = ui!(retain &mut doc, stage =>
//! 	<section ref={&mut el} class="sheet live" class:sub={parent.is_some()}
//! 	         on:click={move |doc, ev| doc.emit(root, SheetAction::Click)}>
//! 		<div class="sh-top">
//! 			<i class="dot"/>
//! 			<span class="kind">{kind}</span>
//! 			if let Some(t) = title { <span class="title">{format!("· {t}")}</span> }
//! 			<span class="time">"0.0s"</span>
//! 		</div>
//! 		for tool in tools, key = tool.id { <Tool name={tool.name} arg={tool.arg}/> }
//! 		<i:chevron-right/>
//! 	</section>
//! );
//! ```
//!
//! - Lowercase tags are `stencil_ui::Tag` variants (`h1` → `Tag::H1`);
//!   uppercase (or path) tags are `stencil_ui::RetainedComponent`s built with
//!   `Props::default()` plus one setter per attribute (`is-open={x}` →
//!   `.is_open(x)`), whose children mount into the component's slot;
//!   `<i:name/>` is the `Icon::Name` component of whichever `Icon` set the
//!   caller has in scope, and `<i:{icon}/>` takes an icon expression and
//!   patches the mounted glyph in place.
//! - `class`, `class:name={bool}`, `style`, `style:property={value}`,
//!   `style:--variable={value}` and `on:event={handler}` apply to the node (or
//!   component root); other element attributes become `set_attr` or
//!   `patch_attr` calls. `event` is any `stencil_input::EventKind`'s `dom_name`
//!   (`click`, `keydown`, `beforeinput`, `magnify`, …); on component tags,
//!   `on:action={|doc, root, action| …}` handles child component actions.
//! - Children are elements, `"text"`, `{expr}` (`PatchChild`), and `for` / `if`
//!   / `match` control flow.
//! - `ref={&mut slot}` writes the visited `NodeId` into a `NodeId` or
//!   `Option<NodeId>`.

#![feature(proc_macro_tracked_path)]

use proc_macro::TokenStream;

mod app;
mod grammar;
mod keymap;
mod markup;
mod props;
mod settings;
mod sheet;
mod ui;

/// Compiles the CSS file named by `stencil_ui::sheet!` into a linked rule tree.
#[proc_macro]
pub fn sheet_impl(input: TokenStream) -> TokenStream {
	sheet::Source::File.expand(input)
}

/// Compiles `stencil_ui::css!` into an immutable linked CSS tree.
#[proc_macro]
pub fn css_impl(input: TokenStream) -> TokenStream {
	sheet::Source::Inline.expand(input)
}

/// Makes an app binary out of its boot function (re-exported as
/// `stencil_window::app`).
///
/// Implements `stencil_window::App` for the app type the function returns
/// and emits a `main` next to it that the binary's `main.rs` imports
/// (`use my_app::main;`): the runtime's command line
/// (`stencil_window::cli::run`), or on the harness `stencil_harness`'s
/// (`stencil_harness::cli::run`: `shot`, `serve`, `ctl`, `--control`), for
/// which it also implements `stencil_harness::Harness`.
///
/// An app that needs no `Doc` hooks of its own returns its
/// `stencil_ui::Document` (`-> Result<Document, String>`, made with
/// `Document::new()`): the attribute then generates the app type, `Page` (a
/// struct holding the document in its `ui` field, beside the boot function
/// and as visible), which the generated impls, `state` and `companions`
/// name. The app's plugins are registered before the boot function runs and
/// installed on the document it returns. Per-frame motion needs no
/// `Doc::tick` either: `Document::on_refresh` runs a callback every frame
/// (reading `doc.now`) until it returns `true`, `Document::after_for` runs
/// one at a time.
///
/// An app is on the
/// harness with the bare `harness` flag or any of the harness's keys
/// (`world`, `help`, `default_shots`, `appearances`, `timeout`, `goldens`,
/// `companions`, `control_sources`); its crate then depends on
/// `stencil-harness` (natively: the harness, `main` and the packaging,
/// launch and inspection keys `icon`, `bundle`, `web_views`, `value_flags`,
/// `single_instance`, `argv`, `state` and `gpu_options` compile on native
/// targets only, so what they name may be native-only).
///
/// On wasm32 it emits the page's `mount(canvas, args)` instead of `main`
/// (`stencil_window::web::mount`: the same identity, window options and
/// extensions on a `<canvas>`), which the app's `cdylib` web crate
/// re-exports (`pub use my_app::mount;`). The page's `args` boot the app
/// through `web_boot` (an `async fn(Vec<String>) -> Result<App, String>`,
/// `App::web_boot`: browser I/O is asynchronous) when given, which makes the
/// boot function native-only; else through the boot function in
/// `Mode::Window`.
///
/// Keys: `name` (binary name) and `window` (`fn() -> WindowOptions`) are
/// required; `value_flags`, `argv`, `state`, `gpu_options` (functions;
/// `gpu_options` a `fn() -> GpuOptions` picking the window's device and
/// API) and
/// `trace` (a `fn(TraceConfig<'_>) -> TraceConfig<'_>`: the app's
/// diagnostics identity, `App::trace`) override the `App` defaults; `world`
/// (its `stencil_harness::scenario::World` commands, default
/// `stencil_harness::scenario::NoWorld`), `help` (a `stencil_harness::Help`:
/// what `<app> help` says about the app), `default_shots`, `appearances`,
/// `timeout` (seconds), `goldens` (directory under the crate), `companions`
/// and `control_sources` (a list of `stencil_harness::control::Source`s:
/// where else control lines come from and a bare `ctl` goes,
/// `Harness::CONTROL_SOURCES`) override the `Harness` defaults.
/// `extensions = [stencil_kit::chrome::Chrome,
/// stencil_devtools::Devtools::new()]` lists the `stencil_window::Extension`s
/// of every document (`App::extensions`), each a `Default` type (a path) or an
/// expression building one: every driver builds them fresh per document (none
/// by default: no tooltips, no drawn context menus, no devtools). An entry may
/// carry attributes: `#[cfg(not(target_arch = "wasm32"))] Devtools` keeps
/// it to native targets.
/// `goldens` resolves beneath
/// `STENCIL_FIXTURE_ROOT` (the app crate directory), defaulting to the checkout
/// only with stencil-harness's default `dev-fixtures` feature and outside
/// `cfg(stencil_shipping)`. Explicit scenario paths need no root.
/// `id = "com.example.app"` (required) and `display_name = "Example"`
/// (default `name`) are the app's identity (`App::ID`, `App::DISPLAY_NAME`),
/// set before anything else runs. `bundle = crate::BUNDLE` (a
/// `stencil_window::BundleConfig`) is its packaging metadata (`App::BUNDLE`):
/// privacy usage descriptions and launch agents `bundle` writes, the URL
/// schemes and file types `register`, `bundle` and
/// `System::register_associations` declare, its `Info.plist` policy and
/// Linux desktop entry. `web_views = crate::WEB_VIEWS` (a
/// `stencil_window::WebViewPolicy`) is what its web views let pages do
/// (`App::WEB_VIEWS`). `icon = "../assets/icon/app"` (a path
/// prefix relative to the invoking file, as for `include_bytes!`) embeds the
/// app icon (`App::ICON`), each target only what it reads:
/// `../assets/icon/app.icns` on macOS, `../assets/icon/app.ico` on Windows and
/// `../assets/icon/png/app-{16,32,48,64,128,256,512,1024}.png` off Apple
/// platforms. The bare `single_instance` flag makes the
/// window mode single-instance under the app id (`App::SINGLE_INSTANCE`): a
/// launch while another instance runs hands its arguments to that one (its
/// `SystemEvent::SecondInstance`, plus `OpenUrl` / `OpenFiles` for its open
/// requests) and exits 0; `shot`, `serve` and `ctl` never claim the lock.
/// `crate = path` (default `::stencil_window`) and `harness_crate = path`
/// (default `::stencil_harness`) name the runtime and the harness the
/// expansion refers to, for crates that reach them under another name.
///
/// ```ignore
/// #[stencil_window::app(name = "example", id = "com.example.app", display_name = "Example",
/// 	world = World, window = window::options, value_flags = ["--repo"], goldens = "goldens",
/// 	state = Example::state, single_instance, bundle = crate::BUNDLE)]
/// fn boot(args: &[String], mode: Mode) -> Result<Example, String> { … }
///
/// // No app type of its own: the attribute makes `Page`.
/// #[stencil_window::app(name = "hello", id = "com.example.hello", window = options, harness)]
/// fn boot(_args: &[String], _mode: Mode) -> Result<Document, String> {
/// 	let mut ui = Document::new();
/// 	let body = ui.body();
/// 	ui!(retain &mut ui, body => <p class="hello">"Hello"</p>);
/// 	Ok(ui)
/// }
/// ```
#[proc_macro_attribute]
pub fn app(attr: TokenStream, item: TokenStream) -> TokenStream {
	match app::expand(attr.into(), item.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}

/// Makes an enum a command grammar (re-exported as
/// `stencil_window::grammar::Grammar`).
///
/// Implements `stencil_window::grammar::Grammar`, `FromStr`, `Display` and
/// `stencil_window::grammar::Arg` from each variant's `#[op("…")]` forms and
/// doc comment.
///
/// A form is words, `{argument}`s (one token, `FromStr` / `Display`),
/// `{argument...}` (the remaining tokens, last) and `[optional]` groups
/// (whose arguments are `Option`s); `#[op(flatten)]` makes the commands of a
/// variant's one field (another grammar) the enum's. The full rules are the
/// `stencil_window::grammar` docs. `#[grammar(crate = path)]` on the enum
/// names the runtime crate the expansion refers to (default
/// `::stencil_window`).
///
/// ```ignore
/// #[derive(Grammar)]
/// pub enum World {
/// 	/// Sets the window glass's opacity.
/// 	#[op("glass {opacity}")]
/// 	Glass(Opacity),
/// 	/// Sets the Bold, Italic or Bold italic font.
/// 	#[op("font-family {style} {families}")]
/// 	FontFamily { style: FontStyle, families: String },
/// 	/// Opens the command palette, typing the query when one is given.
/// 	#[op("palette [{query}]")]
/// 	Palette(Option<String>),
/// 	/// Tabs and navigation.
/// 	#[op(flatten)]
/// 	Nav(Nav),
/// }
/// ```
#[proc_macro_derive(Grammar, attributes(op, grammar))]
pub fn grammar(input: TokenStream) -> TokenStream {
	match grammar::expand(input.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}

/// Gives a widget's prop struct `Default` and one `#[must_use]` builder
/// setter per field (re-exported as `stencil_ui::Props`), each documented
/// by its field's doc comment.
///
/// A setter is named after its field and takes its type; an `Option<T>`
/// field's takes `T` (stored as `Some`), a callback field
/// (`Option<Rc<dyn Fn(…)>>`) takes `impl Fn(…) + 'static`, and scalar
/// fields (`bool`, integers, floats, `char`) get `const` setters. Field
/// attributes: `#[prop(into)]` takes `impl Into<T>`, `#[prop(option)]` makes
/// an `Option` field's setter take the `Option`, `#[prop(skip)]` leaves the
/// field without a setter (the widget writes its own), and
/// `#[prop(default = expr)]` sets its `Default` value (else
/// `Default::default()`, with no bounds added to the struct's generics).
///
/// ```ignore
/// #[derive(Props)]
/// pub struct Select<A: 'static, T: 'static> {
/// 	/// Sets the current value.
/// 	value:     Option<T>,
/// 	/// Names the control (`aria-label`) when no form label does.
/// 	#[prop(into)]
/// 	label:     Option<String>,
/// 	/// Compact (26px) variant for toolbars.
/// 	sm:        bool,
/// 	/// Sets the change callback.
/// 	on_change: Option<Rc<dyn Fn(&mut A, &T)>>,
/// }
/// ```
#[proc_macro_derive(Props, attributes(prop))]
pub fn props(input: TokenStream) -> TokenStream {
	match props::expand(input.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}

/// Declares a settings struct, one declaration per setting; use it as
/// `stencil_settings::settings`, whose crate the expansion names.
///
/// Each field takes its default after `=` (any expression, evaluated by
/// `Default::default`; without one, its type's default), its documentation
/// from its doc comment (required) and its side from `#[side(host)]`,
/// `#[side(viewer)]` or `#[side(host | viewer)]` (the viewer's without one).
/// A `#[section]` field's type is a `#[settings]` struct too, answering for
/// the keys under it. A field's `#[cfg]` gates all it generates.
///
/// Writes the struct without the defaults, its `Default` and its
/// `stencil_settings::Schema`. Goes above `#[derive(…)]`; the crate needs
/// `#![feature(default_field_values)]` for the `=` syntax, although the
/// defaults need not be const.
///
/// ```ignore
/// #[settings]
/// #[derive(Clone, Debug, Serialize, Deserialize)]
/// #[serde(default)]
/// pub struct Settings {
/// 	/// The window's font size (px).
/// 	pub font_size:   u16 = 14,
/// 	/// The shell this machine's panes run.
/// 	#[side(host)]
/// 	pub shell:       String = String::from("/bin/zsh"),
/// 	/// Each machine checks for its own updates.
/// 	#[side(host | viewer)]
/// 	pub auto_update: bool = true,
/// 	/// ACP agents.
/// 	#[section]
/// 	pub agents:      AgentSettings,
/// }
///
/// assert_eq!(Settings::doc(&["font_size"]), Some("The window's font size (px)."));
/// assert_eq!(Settings::side(&["agents", "auto_acp"]), AgentSettings::side(&["auto_acp"]));
/// ```
#[proc_macro_attribute]
pub fn settings(attr: TokenStream, item: TokenStream) -> TokenStream {
	match settings::expand(attr.into(), item.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}

/// Declares an enum of keymap actions, one declaration per action.
///
/// Each action is a unit variant, or a value of a variant with a payload,
/// and its `#[key(…)]` says:
///
/// - `id = "…"`: its name in the keymap (default: the unit variant's name in
///   snake case; a payload's value needs one);
/// - `label = "…"`: the i18n key of what the palette and the Keyboard page call
///   it (`tr!`; its English from the crate's `i18n::t_for`), `label = expr`: a
///   label made at run time, or `text = "…"`: that name as it is, untranslated;
///   every action or none;
/// - `keys = ["…", …]`: its default keys, the first the one menus show;
/// - `of = …`: the payload, one `#[key]` per value (`MoveLines(bool)` takes
///   `#[key(of = false, …)]` and `#[key(of = true, …)]`).
///
/// `#[key(nested = "browse")]` on a variant wrapping another `#[keymap]`
/// enum lists that enum's actions as its own, named `browse.<id>`.
/// `#[keymap(no_keys)]` is for an enum whose default keys are rows of
/// another table, ordered among other actions there: it declares none, and
/// gets no `DEFAULTS` or `keys`. `#[keymap(/// doc` `name: Type = default)]`
/// declares a property every action gives as `#[key(name = …)]` (or takes
/// its default), read by a `const fn name(self) -> Type`.
///
/// Writes `ALL` (every action in declaration order), `DEFAULTS` (every
/// default binding, in declaration order: among actions sharing keys the
/// first declared is ahead), `keys(self)`, `id(self)` (a `String` once an
/// enum nests another), `from_id`, when labelled `label(self)` and
/// `english_label(self)`, and the properties.
///
/// ```ignore
/// #[keymap]
/// #[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// pub enum Chord {
/// 	/// Select the card above.
/// 	#[key(label = "board.select_card_above", keys = ["up", "k"])]
/// 	Up,
/// 	/// Move lines up (`false`) or down.
/// 	#[key(of = false, id = "move_lines_up", label = "code.up", keys = ["alt+up"])]
/// 	#[key(of = true, id = "move_lines_down", label = "code.down", keys = ["alt+down"])]
/// 	MoveLines(bool),
/// }
///
/// assert_eq!(Chord::from_id("up"), Some(Chord::Up));
/// assert_eq!(Chord::DEFAULTS[1], ("k", Chord::Up));
/// ```
#[proc_macro_attribute]
pub fn keymap(attr: TokenStream, item: TokenStream) -> TokenStream {
	match keymap::expand(attr.into(), item.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}

/// Builds retained UI from markup: the expansion of `stencil_ui::ui!`, which
/// passes its `$crate` first so every emitted item is named through it.
///
/// `ui_impl!(krate; retain doc, parent => <root …/>)` and
/// `ui_impl!(krate; patch doc, root => <root …/>)` patch retained DOM slots
/// and return the root `NodeId`.
#[proc_macro]
pub fn ui_impl(input: TokenStream) -> TokenStream {
	match ui::expand(input.into()) {
		Ok(tokens) => tokens.into(),
		Err(error) => error.into_compile_error().into(),
	}
}
