use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use nigiri_agent::tools::ToolLanguage;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::components::Overlay;
use crate::components::keybindings::key;
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::modal::{BORDER, Modal};
use crate::components::scrollbar::{ScrollOwner, render_vertical_scrollbar};
use crate::components::{ModalScroll, hint_footer};
use crate::repaint::Cadence;
use crate::theme;

const TITLE: &str = " Tools ";
const LIST_FOOTER: &[(&str, &str)] = &[("Enter", "details"), ("Esc", "close")];
const DETAIL_FOOTER: &[(&str, &str)] = &[("Esc", "back")];
const WIDTH_PERCENT: u16 = 65;
const MIN_WIDTH: u16 = 40;
const MAX_HEIGHT_PERCENT: u16 = 80;
const NONE: &str = "(none)";
const REQUIRED: &str = "(required)";
const OPTIONAL: &str = "(optional)";
const ENABLED: &str = "enabled";
const DISABLED: &str = "disabled";
const SEP: &str = " \u{00b7} ";
const DETAIL_PREFIX: &str = "  ";
const DETAIL_VALUE_PREFIX: &str = "      ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolParam {
    pub name: String,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub plugin: String,
    pub script: Option<String>,
    pub language: ToolLanguage,
    pub path: Option<String>,
    pub kind: Option<String>,
    pub reach: String,
    pub audiences: Vec<String>,
    pub parameters: Vec<ToolParam>,
    pub enabled: bool,
}

#[derive(Clone)]
struct ToolEntry {
    info: ToolInfo,
    detail_text: String,
}

impl PickerItem for ToolEntry {
    fn label(&self) -> &str {
        &self.info.name
    }

    fn detail(&self) -> Option<&str> {
        Some(&self.detail_text)
    }
}

fn build_entries(infos: &[ToolInfo]) -> Vec<ToolEntry> {
    let mut sorted: Vec<&ToolInfo> = infos.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted
        .into_iter()
        .map(|info| {
            let mut detail = format!("{}{SEP}{}", info.plugin, info.language.label());
            if let Some(script) = &info.script {
                detail.push_str(SEP);
                detail.push_str(script);
            }
            if let Some(kind) = &info.kind {
                detail.push_str(SEP);
                detail.push_str(kind);
            }
            ToolEntry {
                info: info.clone(),
                detail_text: detail,
            }
        })
        .collect()
}

struct ToolDetail {
    info: ToolInfo,
    scroll: ModalScroll,
    area: Rect,
}

pub enum ToolsModalAction {
    Consumed,
    Close,
}

pub struct ToolsModal {
    picker: ListPicker<ToolEntry>,
    infos: Arc<[ToolInfo]>,
    detail: Option<ToolDetail>,
}

impl ToolsModal {
    pub fn new(infos: Arc<[ToolInfo]>) -> Self {
        Self {
            picker: ListPicker::new(ScrollOwner::Tools).with_footer(LIST_FOOTER),
            infos,
            detail: None,
        }
    }

    pub fn open(&mut self) {
        self.detail = None;
        self.picker.open(build_entries(&self.infos), TITLE);
    }

    pub fn is_open(&self) -> bool {
        self.detail.is_some() || self.picker.is_open()
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.detail.is_none() {
            self.picker.handle_paste(text);
        }
    }

    pub fn scroll(&mut self, delta: i32) {
        if let Some(detail) = &mut self.detail {
            detail.scroll.scroll(delta);
        } else {
            self.picker.scroll(delta);
        }
    }

    pub fn scroll_to(&mut self, offset: u32) {
        if let Some(detail) = &mut self.detail {
            detail
                .scroll
                .scroll_to(u16::try_from(offset).unwrap_or(u16::MAX));
        } else {
            self.picker.scroll_to(offset);
        }
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|detail| detail.area.contains(pos))
            || self.picker.contains(pos)
    }

    pub fn handle_key(&mut self, key_event: KeyEvent) -> ToolsModalAction {
        if let Some(detail) = &mut self.detail {
            if key_event.code == KeyCode::Esc {
                self.detail = None;
                return ToolsModalAction::Consumed;
            }
            if key::QUIT.matches(key_event) {
                self.close();
                return ToolsModalAction::Close;
            }
            detail.scroll.handle_key(key_event);
            return ToolsModalAction::Consumed;
        }
        if key_event.code == KeyCode::Enter
            && let Some(entry) = self.picker.selected_item().cloned()
        {
            self.detail = Some(ToolDetail {
                info: entry.info,
                scroll: ModalScroll::new_top(),
                area: Rect::default(),
            });
            return ToolsModalAction::Consumed;
        }
        match self.picker.handle_key(key_event) {
            PickerAction::Consumed => ToolsModalAction::Consumed,
            PickerAction::Select(entry) => {
                self.detail = Some(ToolDetail {
                    info: entry.info,
                    scroll: ModalScroll::new_top(),
                    area: Rect::default(),
                });
                ToolsModalAction::Consumed
            }
            PickerAction::Toggle(..) => ToolsModalAction::Consumed,
            PickerAction::Close => ToolsModalAction::Close,
        }
    }

    pub fn view(&mut self, frame: &mut Frame, area: Rect) -> (Rect, Option<Position>) {
        if let Some(detail) = &mut self.detail {
            return render_detail(frame, area, detail);
        }
        self.picker.view(frame, area)
    }

    pub fn close(&mut self) {
        self.detail = None;
        self.picker.close();
    }

    #[cfg(test)]
    fn detail_info(&self) -> Option<&ToolInfo> {
        self.detail.as_ref().map(|detail| &detail.info)
    }
}

fn value_line(label: &str, value: impl Into<String>) -> Line<'static> {
    let theme = theme::current();
    Line::from(vec![
        Span::styled(format!("{DETAIL_PREFIX}{label:<12}"), theme.keybind_key),
        Span::raw(value.into()),
    ])
}

fn detail_lines(info: &ToolInfo) -> Vec<Line<'static>> {
    let theme = theme::current();
    let mut lines = vec![
        value_line("Name", info.name.clone()),
        value_line("Description", ""),
    ];
    if info.description.is_empty() {
        lines.push(Line::from(format!("{DETAIL_VALUE_PREFIX}{NONE}")));
    } else {
        for line in info.description.lines() {
            lines.push(Line::from(format!("{DETAIL_VALUE_PREFIX}{line}")));
        }
    }
    lines.extend([
        value_line("Plugin", info.plugin.clone()),
        value_line("Script", info.script.clone().unwrap_or_else(|| NONE.into())),
        value_line("Language", info.language.to_string()),
        value_line("Path", info.path.clone().unwrap_or_else(|| NONE.into())),
        value_line("Reach", info.reach.clone()),
        value_line(
            "Audiences",
            if info.audiences.is_empty() {
                NONE.to_owned()
            } else {
                info.audiences.join(", ")
            },
        ),
        value_line("Kind", info.kind.clone().unwrap_or_else(|| NONE.into())),
        value_line("Status", if info.enabled { ENABLED } else { DISABLED }),
    ]);
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!("{DETAIL_PREFIX}Parameters"),
        theme.keybind_section,
    )));
    if info.parameters.is_empty() {
        lines.push(Line::from(format!("{DETAIL_VALUE_PREFIX}{NONE}")));
    } else {
        for param in &info.parameters {
            let mark = if param.required { REQUIRED } else { OPTIONAL };
            lines.push(Line::from(format!(
                "{DETAIL_VALUE_PREFIX}{} {mark}",
                param.name
            )));
        }
    }
    lines
}

fn render_detail(
    frame: &mut Frame,
    area: Rect,
    detail: &mut ToolDetail,
) -> (Rect, Option<Position>) {
    let lines = detail_lines(&detail.info);
    let total = lines.len() as u16;
    let cols = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let modal = Modal {
        title: TITLE,
        width_percent: WIDTH_PERCENT,
        min_width: MIN_WIDTH.max(cols + BORDER),
        max_height_percent: MAX_HEIGHT_PERCENT,
    };
    let (popup, inner) =
        modal.render_with_footer(frame, area, total, Some(hint_footer(DETAIL_FOOTER)));
    detail.area = inner;
    let viewport_h = inner.height;
    detail.scroll.update_dimensions(total, viewport_h);
    let scroll = detail.scroll.offset();
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
    if total > viewport_h {
        render_vertical_scrollbar(
            frame,
            inner,
            ScrollOwner::Tools,
            u32::from(total),
            u32::from(scroll),
        );
    }
    (popup, None)
}

impl Overlay for ToolsModal {
    fn is_prompting(&self) -> bool {
        false
    }

    fn is_open(&self) -> bool {
        self.is_open()
    }

    fn close(&mut self) {
        self.close()
    }

    fn cadence(&self) -> Cadence {
        self.picker.cadence()
    }
}

#[cfg(test)]
impl ToolsModalAction {
    fn is_consumed(&self) -> bool {
        matches!(self, Self::Consumed)
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use test_case::test_case;

    use super::*;
    use crate::components::buffer_text;
    use crate::components::key as key_ev;
    use crate::components::keybindings::key as kb;

    const DISABLED_NAME: &str = "zed";
    const ENABLED_NAME: &str = "alpha";
    const PLUGIN: &str = "planner";
    const SCRIPT: &str = "deploy.sh";
    const KIND: &str = "shell";
    const PATH: &str = "/plugins/planner/init.lua";
    const REACH: &str = "fs_read";
    const DESCRIPTION: &str = "Plans the work";

    fn tool(name: &str, enabled: bool) -> ToolInfo {
        ToolInfo {
            name: name.into(),
            description: DESCRIPTION.into(),
            plugin: PLUGIN.into(),
            script: Some(SCRIPT.into()),
            language: ToolLanguage::Lua,
            path: Some(PATH.into()),
            kind: Some(KIND.into()),
            reach: REACH.into(),
            audiences: vec!["main".into(), "research_sub".into()],
            parameters: vec![
                ToolParam {
                    name: "path".into(),
                    required: true,
                },
                ToolParam {
                    name: "limit".into(),
                    required: false,
                },
            ],
            enabled,
        }
    }

    fn modal() -> ToolsModal {
        ToolsModal::new(Arc::from([
            tool(DISABLED_NAME, false),
            tool(ENABLED_NAME, true),
        ]))
    }

    fn rendered(modal: &mut ToolsModal) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                modal.view(frame, frame.area());
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn entries_are_sorted_with_plugin_language_script_and_kind() {
        let entries = build_entries(&[tool(DISABLED_NAME, false), tool(ENABLED_NAME, true)]);
        let details: Vec<_> = entries
            .iter()
            .map(|entry| (entry.label(), entry.detail()))
            .collect();
        let expected_detail = format!("{PLUGIN}{SEP}lua{SEP}{SCRIPT}{SEP}{KIND}");
        assert_eq!(
            details,
            [
                (ENABLED_NAME, Some(expected_detail.as_str())),
                (DISABLED_NAME, Some(expected_detail.as_str())),
            ]
        );
    }

    #[test]
    fn enter_opens_detail_and_esc_returns_to_list() {
        let mut modal = modal();
        modal.open();
        assert!(modal.handle_key(key_ev(KeyCode::Enter)).is_consumed());

        let info = modal.detail_info().expect("detail opened");
        assert_eq!(info.name, ENABLED_NAME);
        let screen = rendered(&mut modal);
        for expected in [
            ENABLED_NAME,
            DESCRIPTION,
            PLUGIN,
            SCRIPT,
            "lua",
            PATH,
            REACH,
            "main, research_sub",
            KIND,
            ENABLED,
            REQUIRED,
            OPTIONAL,
            "path (required)",
            "limit (optional)",
        ] {
            assert!(
                screen.contains(expected),
                "{expected} missing in {screen:?}"
            );
        }

        modal.handle_key(key_ev(KeyCode::Esc));
        assert!(modal.detail_info().is_none());
        assert!(modal.is_open(), "Esc in detail returns to the list");
        assert!(modal.picker.selected_item().is_some());
    }

    #[test]
    fn disabled_tool_shows_disabled_state() {
        let mut modal = ToolsModal::new(Arc::from([tool(DISABLED_NAME, false)]));
        modal.open();
        modal.handle_key(key_ev(KeyCode::Enter));
        let screen = rendered(&mut modal);
        assert!(screen.contains(DISABLED), "got {screen:?}");
    }

    #[test]
    fn esc_in_list_closes_modal() {
        let mut modal = modal();
        modal.open();
        let action = modal.handle_key(key_ev(KeyCode::Esc));
        assert!(matches!(action, ToolsModalAction::Close));
        assert!(!modal.is_open());
    }

    #[test]
    fn ctrl_c_closes_detail() {
        let mut modal = modal();
        modal.open();
        modal.handle_key(key_ev(KeyCode::Enter));
        let action = modal.handle_key(kb::QUIT.to_key_event());
        assert!(matches!(action, ToolsModalAction::Close));
        assert!(!modal.is_open());
    }

    #[test_case(key_ev(KeyCode::Esc) ; "esc")]
    #[test_case(kb::QUIT.to_key_event() ; "ctrl_c")]
    fn close_keys_work_in_list(key_event: KeyEvent) {
        let mut modal = modal();
        modal.open();
        assert!(matches!(
            modal.handle_key(key_event),
            ToolsModalAction::Close
        ));
        assert!(!modal.is_open());
    }

    #[test]
    fn paste_searches_the_list() {
        let mut modal = modal();
        modal.open();
        modal.handle_paste(DISABLED_NAME);
        modal.handle_key(key_ev(KeyCode::Enter));
        assert_eq!(modal.detail_info().unwrap().name, DISABLED_NAME);
    }

    #[test]
    fn paste_is_ignored_in_detail() {
        let mut modal = modal();
        modal.open();
        modal.handle_key(key_ev(KeyCode::Enter));
        modal.handle_paste(DISABLED_NAME);
        modal.handle_key(key_ev(KeyCode::Esc));
        assert_eq!(
            modal.picker.selected_item().unwrap().info.name,
            ENABLED_NAME
        );
    }

    #[test]
    fn detail_scrolls() {
        let mut info = tool(ENABLED_NAME, true);
        info.description = (0..40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut modal = ToolsModal::new(Arc::from([info]));
        modal.open();
        modal.handle_key(key_ev(KeyCode::Enter));
        let first = rendered(&mut modal);
        modal.handle_key(key_ev(KeyCode::PageDown));
        let second = rendered(&mut modal);
        assert_ne!(first, second);
    }
}
