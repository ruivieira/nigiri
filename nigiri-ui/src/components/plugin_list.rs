use std::sync::Arc;

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use crate::components::Overlay;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Cadence;

const TITLE: &str = " Plugin List ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLanguage {
    Python,
    Script,
}

impl PluginLanguage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Script => "script",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    pub name: String,
    pub language: PluginLanguage,
    pub tool_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRunOutput {
    pub text: String,
    pub is_error: bool,
}

pub trait PluginRunner: Send + Sync {
    fn run(&self, plugin: &str, language: PluginLanguage) -> Result<PluginRunOutput, String>;
}

fn error_line(error: &str) -> &str {
    error.lines().next().unwrap_or(error).trim()
}

fn build_entries(infos: &[PluginInfo]) -> Vec<PluginEntry> {
    infos
        .iter()
        .map(|info| PluginEntry {
            name: info.name.clone(),
            language: info.language,
            detail_text: match &info.error {
                Some(error) => format!(
                    "{} \u{00b7} error: {}",
                    info.language.label(),
                    error_line(error)
                ),
                None if info.tool_count == 0 => {
                    format!("{} \u{00b7} no tools", info.language.label())
                }
                None => format!(
                    "{} \u{00b7} {} tools",
                    info.language.label(),
                    info.tool_count
                ),
            },
        })
        .collect()
}

pub enum PluginListAction {
    Consumed,
    Run {
        plugin: String,
        language: PluginLanguage,
    },
    Close,
}

struct PluginEntry {
    name: String,
    language: PluginLanguage,
    detail_text: String,
}

impl PickerItem for PluginEntry {
    fn label(&self) -> &str {
        &self.name
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail_text)
    }
}

pub struct PluginList {
    picker: ListPicker<PluginEntry>,
    infos: Arc<[PluginInfo]>,
}

impl PluginList {
    pub fn new(infos: Arc<[PluginInfo]>) -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::PluginList),
            infos,
        }
    }

    pub fn open(&mut self) {
        self.picker.open(build_entries(&self.infos), TITLE);
    }

    pub fn is_open(&self) -> bool {
        self.picker.is_open()
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.picker.handle_paste(text);
    }

    pub fn scroll_to(&mut self, offset: u32) {
        self.picker.scroll_to(offset);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PluginListAction {
        match self.picker.handle_key(key) {
            PickerAction::Consumed => PluginListAction::Consumed,
            PickerAction::Select(entry) => PluginListAction::Run {
                plugin: entry.name,
                language: entry.language,
            },
            PickerAction::Toggle(..) => PluginListAction::Consumed,
            PickerAction::Close => PluginListAction::Close,
        }
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        self.picker.view(frame, area)
    }
}

impl Overlay for PluginList {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.picker.close()
    }

    fn cadence(&self) -> Cadence {
        self.picker.cadence()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::key;
    use crate::components::keybindings::key as kb;
    use crossterm::event::{KeyCode, KeyEvent};
    use test_case::test_case;

    fn plugin(
        name: &str,
        language: PluginLanguage,
        tool_count: usize,
        error: Option<&str>,
    ) -> PluginInfo {
        PluginInfo {
            name: name.into(),
            language,
            tool_count,
            error: error.map(str::to_owned),
        }
    }

    fn picker() -> PluginList {
        PluginList::new(Arc::from([
            plugin("hello", PluginLanguage::Python, 1, None),
            plugin(
                "broken",
                PluginLanguage::Script,
                0,
                Some("boom\nsecond line"),
            ),
            plugin("empty", PluginLanguage::Python, 0, None),
        ]))
    }

    #[test]
    fn entries_show_language_tool_count_and_error() {
        let entries = build_entries(&[
            plugin("hello", PluginLanguage::Python, 2, None),
            plugin("empty", PluginLanguage::Python, 0, None),
            plugin("broken", PluginLanguage::Script, 0, Some("bad\nline")),
        ]);
        let details: Vec<_> = entries
            .iter()
            .map(|entry| (entry.label(), entry.detail()))
            .collect();
        assert_eq!(
            details,
            [
                ("hello", Some("python \u{00b7} 2 tools")),
                ("empty", Some("python \u{00b7} no tools")),
                ("broken", Some("script \u{00b7} error: bad")),
            ]
        );
    }

    #[test]
    fn script_entry_shows_script_language() {
        let entries = build_entries(&[plugin("deploy", PluginLanguage::Script, 3, None)]);
        assert_eq!(entries[0].label(), "deploy");
        assert_eq!(entries[0].detail(), Some("script \u{00b7} 3 tools"));
    }

    #[test]
    fn enter_runs_selected_plugin_and_closes() {
        let mut picker = picker();
        picker.open();
        let action = picker.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            action,
            PluginListAction::Run {
                ref plugin,
                language: PluginLanguage::Python,
            } if plugin == "hello"
        ));
        assert!(!picker.is_open());
    }

    #[test_case(key(KeyCode::Esc) ; "esc_closes")]
    #[test_case(kb::QUIT.to_key_event() ; "ctrl_c_closes")]
    fn close_keys(cancel_key: KeyEvent) {
        let mut picker = picker();
        picker.open();
        let action = picker.handle_key(cancel_key);
        assert!(matches!(action, PluginListAction::Close));
        assert!(!picker.is_open());
    }

    #[test]
    fn paste_filters_to_runnable_plugin() {
        let mut picker = picker();
        picker.open();
        picker.handle_paste("broken");
        let action = picker.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            action,
            PluginListAction::Run {
                ref plugin,
                language: PluginLanguage::Script,
            } if plugin == "broken"
        ));
    }
}
