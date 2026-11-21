// Copyright © 2026 ComfyHome™
// All rights reserved.
//
// Licensed under the ComfyGit SA-PS License
//
// For details, see the LICENSE file in the repository root.

//! Worktree comment rules UI (Project Settings → Git → Worktrees).
//!
//! One row per rule: file picker + action selector + line spec input +
//! Delete.  The rules are project-level (`project.worktree_rules`): `cg wt new`
//! applies each rule's action, `cg wt end` / `cg wt end local` applies the
//! inverse before merging.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use crate::{
    config::{ProjectConfig, WorktreeCommentRule, WorktreeRuleAction},
    workflow::dialogs::TextInput,
};

use super::{
    App, BROWSE_BUTTON_WIDTH, HitAction, HitTarget, normalize_path_for_repo_root,
    project_settings::{ProjectSettingsFocus, ProjectSettingsRow, ProjectSettingsState},
};

const WT_RULE_ADD_BUTTON_WIDTH: u16 = 12;
const WT_RULE_ADD_BUTTON_LABEL: &str = "Add Rule";
const WT_RULE_ACTION_WIDTH: u16 = 33;
const WT_RULE_LINES_WIDTH: u16 = 16;
const WT_RULE_DELETE_WIDTH: u16 = 9;

#[derive(Clone)]
pub(crate) struct WorktreeRuleEntryState {
    pub file_path: TextInput,
    pub action: WorktreeRuleAction,
    pub lines: TextInput,
}

impl Default for WorktreeRuleEntryState {
    fn default() -> Self {
        Self {
            file_path: TextInput::with_value(""),
            action: WorktreeRuleAction::UncommentOnCreate,
            lines: TextInput::with_value(""),
        }
    }
}

/// Loads the project-level rules into the settings state.  `scope_index` is
/// only used to resolve the repo root for path normalization — the rules
/// themselves are not scoped.
pub(crate) fn sync_worktree_rule_state(
    state: &mut ProjectSettingsState,
    project: &ProjectConfig,
    scope_index: usize,
) {
    let repo_root = project
        .repo_config_for_scope(scope_index)
        .map(|repo| repo.local_root.clone())
        .unwrap_or_default();
    state.worktree_rules = project
        .worktree_rules
        .iter()
        .map(|rule| WorktreeRuleEntryState {
            file_path: TextInput::with_value(normalize_path_for_repo_root(
                &rule.file_path,
                &repo_root,
            )),
            action: rule.action,
            lines: TextInput::with_value(rule.lines.clone()),
        })
        .collect();
}

/// Writes the rules back to the project config.  Entries without a file path
/// are dropped.
pub(crate) fn persist_worktree_rule_state(
    project: &mut ProjectConfig,
    scope_index: usize,
    state: &ProjectSettingsState,
) {
    let repo_root = project
        .repo_config_for_scope(scope_index)
        .map(|repo| repo.local_root.clone())
        .unwrap_or_default();
    project.worktree_rules = state
        .worktree_rules
        .iter()
        .filter(|entry| !entry.file_path.value().trim().is_empty())
        .map(|entry| WorktreeCommentRule {
            file_path: normalize_path_for_repo_root(entry.file_path.value(), &repo_root),
            action: entry.action,
            lines: entry.lines.value().trim().to_string(),
        })
        .collect();
}

pub(crate) fn append_worktree_rule_rows(
    rows: &mut Vec<ProjectSettingsRow>,
    state: &ProjectSettingsState,
) {
    rows.push(ProjectSettingsRow::Spacer(1));
    rows.push(ProjectSettingsRow::Text(Line::from("Worktrees").bold()));
    rows.push(ProjectSettingsRow::Text(Line::from(
        "Toggle comment markers on the given lines while a worktree exists:",
    )));
    for index in 0..state.worktree_rules.len() {
        rows.push(ProjectSettingsRow::WorktreeRule {
            index: index as u16,
        });
    }
    rows.push(ProjectSettingsRow::WorktreeRuleAddButton);
}

pub(crate) fn append_worktree_rule_fields(
    fields: &mut Vec<ProjectSettingsFocus>,
    state: &ProjectSettingsState,
) {
    for index in 0..state.worktree_rules.len() {
        let index = index as u16;
        fields.push(ProjectSettingsFocus::WorktreeRuleFile(index));
        fields.push(ProjectSettingsFocus::WorktreeRuleAction(index));
        fields.push(ProjectSettingsFocus::WorktreeRuleLines(index));
        fields.push(ProjectSettingsFocus::WorktreeRuleDelete(index));
    }
    fields.push(ProjectSettingsFocus::WorktreeRuleAdd);
}

pub(crate) fn render_worktree_rule_row(
    app: &mut App,
    frame: &mut Frame,
    row_area: Rect,
    row: &ProjectSettingsRow,
    focused_field: ProjectSettingsFocus,
) {
    match row {
        ProjectSettingsRow::WorktreeRule { index } => {
            render_rule_row(app, frame, row_area, *index, focused_field);
        }
        ProjectSettingsRow::WorktreeRuleAddButton => {
            render_add_button(app, frame, row_area, focused_field);
        }
        _ => {}
    }
}

fn render_rule_row(
    app: &mut App,
    frame: &mut Frame,
    area: Rect,
    index: u16,
    focused_field: ProjectSettingsFocus,
) {
    let Some(entry) = app
        .project_settings_state
        .worktree_rules
        .get(index as usize)
    else {
        return;
    };
    let file_focus = ProjectSettingsFocus::WorktreeRuleFile(index);
    let action_focus = ProjectSettingsFocus::WorktreeRuleAction(index);
    let lines_focus = ProjectSettingsFocus::WorktreeRuleLines(index);
    let delete_focus = ProjectSettingsFocus::WorktreeRuleDelete(index);
    let file_focused = focused_field == file_focus;
    let action_focused = focused_field == action_focus;
    let lines_focused = focused_field == lines_focus;
    let delete_focused = focused_field == delete_focus;

    let inset = control_inset(area);
    let row = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(10),
            Constraint::Length(1),
            Constraint::Length(BROWSE_BUTTON_WIDTH),
            Constraint::Length(1),
            Constraint::Length(WT_RULE_ACTION_WIDTH),
            Constraint::Length(1),
            Constraint::Length(WT_RULE_LINES_WIDTH),
            Constraint::Length(1),
            Constraint::Length(WT_RULE_DELETE_WIDTH),
        ])
        .split(inset);

    let cell_height = area.height.min(3);

    let file_area = center_vertically(row[0], cell_height);
    let file_block = if file_focused {
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
    } else {
        Block::default().borders(Borders::ALL)
    };
    let file_value = entry
        .file_path
        .display_line_with_width(file_focused, inner_field_width(row[0].width));
    frame.render_widget(Paragraph::new(file_value).block(file_block), file_area);

    let browse_area = center_vertically(row[2], cell_height);
    let browse_style = if file_focused {
        Style::default().fg(Color::Black).bg(Color::Cyan)
    } else {
        Style::default().fg(Color::Black).bg(Color::DarkGray)
    };
    frame.render_widget(
        Paragraph::new("Browse")
            .alignment(Alignment::Center)
            .style(browse_style)
            .block(Block::default().borders(Borders::ALL)),
        browse_area,
    );

    let action_area = center_vertically(row[4], cell_height);
    let action_block = if action_focused {
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
    } else {
        Block::default().borders(Borders::ALL)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::from(format!(
            "< {} >",
            entry.action.display_name()
        ))))
        .alignment(Alignment::Center)
        .block(action_block),
        action_area,
    );

    let lines_area = center_vertically(row[6], cell_height);
    let lines_block = if lines_focused {
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
    } else {
        Block::default().borders(Borders::ALL)
    };
    let lines_value = entry
        .lines
        .display_line_with_width(lines_focused, inner_field_width(row[6].width));
    frame.render_widget(Paragraph::new(lines_value).block(lines_block), lines_area);

    let delete_area = center_vertically(row[8], cell_height);
    let delete_style = if delete_focused {
        Style::default().fg(Color::White).bg(Color::Red)
    } else {
        Style::default()
            .fg(Color::Rgb(255, 180, 180))
            .bg(Color::Rgb(80, 20, 20))
    };
    frame.render_widget(
        Paragraph::new("Delete")
            .alignment(Alignment::Center)
            .style(delete_style)
            .block(Block::default().borders(Borders::ALL)),
        delete_area,
    );

    app.hit_targets.push(HitTarget::new(
        file_area,
        HitAction::SelectProjectSettingsField(file_focus),
    ));
    app.hit_targets.push(HitTarget::new(
        browse_area,
        HitAction::BrowseProjectSettingsField(file_focus),
    ));
    app.hit_targets.push(HitTarget::new(
        action_area,
        HitAction::SelectProjectSettingsField(action_focus),
    ));
    app.hit_targets.push(HitTarget::new(
        lines_area,
        HitAction::SelectProjectSettingsField(lines_focus),
    ));
    app.hit_targets.push(HitTarget::new(
        delete_area,
        HitAction::SelectProjectSettingsField(delete_focus),
    ));
}

fn render_add_button(
    app: &mut App,
    frame: &mut Frame,
    area: Rect,
    focused_field: ProjectSettingsFocus,
) {
    let focused = focused_field == ProjectSettingsFocus::WorktreeRuleAdd;
    let inset = control_inset(area);
    let row = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(WT_RULE_ADD_BUTTON_WIDTH),
            Constraint::Min(0),
        ])
        .split(inset);
    let button_area = center_vertically(row[0], area.height.min(3));
    let (fg, bg) = if focused {
        (Color::Black, Color::Green)
    } else {
        (Color::Rgb(180, 255, 180), Color::Rgb(20, 80, 20))
    };
    let fill = Style::default().fg(fg).bg(bg);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(fill)
        .style(fill);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(WT_RULE_ADD_BUTTON_LABEL, fill)))
            .alignment(Alignment::Center)
            .block(block),
        button_area,
    );
    app.hit_targets.push(HitTarget::new(
        button_area,
        HitAction::SelectProjectSettingsField(ProjectSettingsFocus::WorktreeRuleAdd),
    ));
}

/// Adds a new empty rule and focuses its file field.
pub(crate) fn add_worktree_rule(state: &mut ProjectSettingsState) {
    state.worktree_rules.push(WorktreeRuleEntryState::default());
    state.focus = ProjectSettingsFocus::WorktreeRuleFile((state.worktree_rules.len() - 1) as u16);
    state.follow_focus = true;
}

/// Removes a rule and moves focus to the Add button (always present).
pub(crate) fn delete_worktree_rule(state: &mut ProjectSettingsState, index: u16) {
    let idx = index as usize;
    if idx < state.worktree_rules.len() {
        state.worktree_rules.remove(idx);
        state.focus = ProjectSettingsFocus::WorktreeRuleAdd;
        state.follow_focus = true;
    }
}

pub(crate) fn set_worktree_rule_file_from_browse(
    state: &mut ProjectSettingsState,
    index: u16,
    value: String,
) {
    if let Some(entry) = state.worktree_rules.get_mut(index as usize) {
        entry.file_path.set_value(value);
    }
}

/// Inner width of a bordered field cell (unlike `visible_field_width`, which
/// additionally subtracts a form-label column these cells don't have).
fn inner_field_width(cell_width: u16) -> usize {
    cell_width.saturating_sub(2).max(1) as usize
}

fn control_inset(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(2),
        y: area.y,
        width: area.width.saturating_sub(2),
        height: area.height,
    }
}

fn center_vertically(area: Rect, content_height: u16) -> Rect {
    crate::tui::center_vertically(area, content_height)
}
