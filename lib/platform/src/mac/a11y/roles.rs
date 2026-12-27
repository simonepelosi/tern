use accesskit::{Node, Role, Toggled};
use objc2_foundation::{NSString, ns_string};

pub(super) fn scroll(n: &Node) -> bool {
	n.role() == Role::ScrollView || n.scroll_y().is_some() || n.scroll_x().is_some()
}
pub(super) fn role(n: &Node) -> &'static NSString {
	match n.role() {
		// AppKit's `NSWindow` is the window; the tree's root is its content,
		// not a second `AXWindow` that would stop a window manager resolving
		// the element under the pointer.
		Role::Window => ns_string!("AXGroup"),
		Role::Dialog | Role::AlertDialog => ns_string!("AXWindow"),
		Role::Button if n.toggled().is_none() => ns_string!("AXButton"),
		Role::Button | Role::CheckBox | Role::Switch => ns_string!("AXCheckBox"),
		Role::Tab | Role::RadioButton => ns_string!("AXRadioButton"),
		Role::RadioGroup => ns_string!("AXRadioGroup"),
		Role::Link => ns_string!("AXLink"),
		Role::Label | Role::ListBoxOption => ns_string!("AXStaticText"),
		Role::TextInput
		| Role::PasswordInput
		| Role::EmailInput
		| Role::SearchInput
		| Role::UrlInput
		| Role::NumberInput
		| Role::PhoneNumberInput => ns_string!("AXTextField"),
		Role::MultilineTextInput | Role::Terminal => ns_string!("AXTextArea"),
		Role::Heading => ns_string!("AXHeading"),
		Role::List | Role::ListBox | Role::DescriptionList => ns_string!("AXList"),
		Role::Grid | Role::Table => ns_string!("AXTable"),
		Role::Row | Role::TreeItem => ns_string!("AXRow"),
		Role::Cell | Role::GridCell | Role::RowHeader | Role::ColumnHeader => ns_string!("AXCell"),
		Role::Tree | Role::TreeGrid => ns_string!("AXOutline"),
		Role::TabList => ns_string!("AXTabGroup"),
		Role::Menu => ns_string!("AXMenu"),
		Role::MenuBar => ns_string!("AXMenuBar"),
		Role::MenuItem | Role::MenuItemCheckBox | Role::MenuItemRadio => ns_string!("AXMenuItem"),
		Role::Toolbar => ns_string!("AXToolbar"),
		Role::ScrollBar => ns_string!("AXScrollBar"),
		Role::Slider => ns_string!("AXSlider"),
		Role::SpinButton => ns_string!("AXIncrementor"),
		Role::ProgressIndicator => ns_string!("AXProgressIndicator"),
		Role::Meter => ns_string!("AXLevelIndicator"),
		Role::Splitter => ns_string!("AXSplitter"),
		Role::Image => ns_string!("AXImage"),
		Role::ComboBox => ns_string!("AXPopUpButton"),
		Role::EditableComboBox => ns_string!("AXComboBox"),
		Role::GenericContainer | Role::Group if n.text_selection().is_some() => {
			ns_string!("AXTextArea")
		},
		Role::ScrollView => ns_string!("AXScrollArea"),
		Role::GenericContainer | Role::Group if scroll(n) => ns_string!("AXScrollArea"),
		_ => ns_string!("AXGroup"),
	}
}
pub(super) fn subrole(n: &Node) -> Option<&'static NSString> {
	Some(match n.role() {
		Role::Switch => ns_string!("AXSwitch"),
		Role::Button if n.toggled().is_some() => ns_string!("AXToggle"),
		Role::SearchInput => ns_string!("AXSearchField"),
		Role::PasswordInput => ns_string!("AXSecureTextField"),
		Role::Tab => ns_string!("AXTabButton"),
		Role::TabPanel => ns_string!("AXTabPanel"),
		Role::TreeItem => ns_string!("AXOutlineRow"),
		Role::AlertDialog | Role::Dialog => ns_string!("AXDialog"),
		Role::Banner => ns_string!("AXLandmarkBanner"),
		Role::Main => ns_string!("AXLandmarkMain"),
		Role::Search => ns_string!("AXLandmarkSearch"),
		Role::Region => ns_string!("AXLandmarkRegion"),
		Role::Form => ns_string!("AXLandmarkForm"),
		Role::Navigation => ns_string!("AXLandmarkNavigation"),
		Role::ContentInfo => ns_string!("AXLandmarkContentInfo"),
		Role::Complementary => ns_string!("AXLandmarkComplementary"),
		Role::Article => ns_string!("AXDocumentArticle"),
		Role::Document => ns_string!("AXDocument"),
		Role::Application => ns_string!("AXWebApplication"),
		Role::Code => ns_string!("AXCodeStyleGroup"),
		Role::ContentDeletion => ns_string!("AXDeleteStyleGroup"),
		Role::ContentInsertion => ns_string!("AXInsertStyleGroup"),
		Role::Definition => ns_string!("AXDefinition"),
		Role::Term => ns_string!("AXTerm"),
		Role::Alert => ns_string!("AXApplicationAlert"),
		Role::Emphasis => ns_string!("AXEmphasisStyleGroup"),
		Role::Strong => ns_string!("AXStrongStyleGroup"),
		Role::Math => ns_string!("AXDocumentMath"),
		Role::Log => ns_string!("AXApplicationLog"),
		Role::Timer => ns_string!("AXApplicationTimer"),
		Role::Status => ns_string!("AXApplicationStatus"),
		Role::Tooltip => ns_string!("AXUserInterfaceTooltip"),
		Role::Meter => ns_string!("AXMeter"),
		Role::Note => ns_string!("AXDocumentNote"),
		Role::Marquee => ns_string!("AXApplicationMarquee"),
		Role::SectionFooter => ns_string!("AXSectionFooter"),
		Role::SectionHeader => ns_string!("AXSectionHeader"),
		_ => return None,
	})
}

pub(super) fn container(r: Role) -> bool {
	matches!(
		r,
		Role::List
			| Role::ListBox
			| Role::Table
			| Role::Grid
			| Role::TreeGrid
			| Role::Tree
			| Role::TabList
			| Role::RadioGroup
	)
}
pub(super) fn item(r: Role) -> bool {
	matches!(
		r,
		Role::ListItem
			| Role::ListBoxOption
			| Role::Row
			| Role::TreeItem
			| Role::Tab
			| Role::RadioButton
	)
}
pub(super) fn text(n: &Node) -> bool {
	n.text_selection().is_some()
		|| matches!(
			n.role(),
			Role::TextInput
				| Role::SearchInput
				| Role::PasswordInput
				| Role::NumberInput
				| Role::PhoneNumberInput
				| Role::UrlInput
				| Role::EmailInput
				| Role::MultilineTextInput
				| Role::Terminal
		)
}
fn label_value(r: Role) -> bool {
	matches!(r, Role::Label | Role::ListBoxOption)
}
pub(super) fn title(n: &Node) -> Option<&str> {
	(!label_value(n.role())).then(|| n.label()).flatten()
}
#[derive(Debug, PartialEq)]
pub(super) enum Value<'a> {
	Number(f64),
	State(i32),
	Text(&'a str),
}
pub(super) fn value(n: &Node) -> Option<Value<'_>> {
	if let Some(t) = n.toggled() {
		return Some(Value::State(match t {
			Toggled::False => 0,
			Toggled::True => 1,
			Toggled::Mixed => 2,
		}));
	}
	if n.role() == Role::Tab {
		return Some(Value::State(i32::from(n.is_selected() == Some(true))));
	}
	if n.role() == Role::Heading
		&& let Some(level) = n.level()
	{
		return Some(Value::Number(level as f64));
	}
	if label_value(n.role())
		&& let Some(label) = n.label()
	{
		return Some(Value::Text(label));
	}
	n.value()
		.map(Value::Text)
		.or_else(|| n.numeric_value().map(Value::Number))
}
