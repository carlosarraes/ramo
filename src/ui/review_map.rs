use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use crate::review_map::{ReviewMapRow, ReviewMapSnapshot};

use super::review::ReviewHeading;
use super::themes::AppTheme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMapHitTarget {
    ToggleGroup { group_id: String },
    OpenFile { file_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewMapHit {
    pub area: Rect,
    pub target: ReviewMapHitTarget,
}

pub struct ReviewMapWidget<'a> {
    heading: &'a ReviewHeading,
    snapshot: &'a ReviewMapSnapshot,
    theme: &'a AppTheme,
    notice: Option<&'a str>,
}

impl<'a> ReviewMapWidget<'a> {
    pub fn new(
        heading: &'a ReviewHeading,
        snapshot: &'a ReviewMapSnapshot,
        theme: &'a AppTheme,
    ) -> Self {
        Self {
            heading,
            snapshot,
            theme,
            notice: None,
        }
    }

    /// See `PrDescriptionWidget::notice` — the map covers the review footer too.
    pub fn notice(mut self, notice: Option<&'a str>) -> Self {
        self.notice = notice;
        self
    }
}

impl Widget for ReviewMapWidget<'_> {
    fn render(self, area: Rect, buffer: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        buffer.set_style(
            area,
            Style::default()
                .fg(self.theme.text)
                .bg(self.theme.background),
        );
        let layout = map_layout(area);
        render_header(
            layout.header,
            buffer,
            self.heading,
            self.snapshot,
            self.theme,
        );
        render_state(layout.state, buffer, self.snapshot, self.theme);
        render_rows(layout.content, buffer, self.snapshot, self.theme);
        render_footer(
            layout.footer,
            buffer,
            self.snapshot,
            self.notice,
            self.theme,
        );
    }
}

pub fn review_map_hits(area: Rect, snapshot: &ReviewMapSnapshot) -> Vec<ReviewMapHit> {
    let content = map_layout(area).content;
    visible_rows(content, snapshot)
        .into_iter()
        .enumerate()
        .map(|(offset, row)| ReviewMapHit {
            area: Rect::new(
                content.x,
                content.y.saturating_add(offset as u16),
                content.width,
                1,
            ),
            target: match row {
                ReviewMapRow::Group { id, .. } | ReviewMapRow::Chapter { id, .. } => {
                    ReviewMapHitTarget::ToggleGroup {
                        group_id: id.clone(),
                    }
                }
                ReviewMapRow::File { id, .. } | ReviewMapRow::ChapterFile { id, .. } => {
                    ReviewMapHitTarget::OpenFile {
                        file_id: id.clone(),
                    }
                }
            },
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct MapLayout {
    header: Rect,
    state: Rect,
    content: Rect,
    footer: Rect,
}

fn map_layout(area: Rect) -> MapLayout {
    let header_height = u16::from(area.height >= 1);
    let footer_height = u16::from(area.height >= 2);
    let state_height = u16::from(area.height >= 3);
    let body_height = area
        .height
        .saturating_sub(header_height + state_height + footer_height);
    MapLayout {
        header: Rect::new(area.x, area.y, area.width, header_height),
        state: Rect::new(
            area.x,
            area.y.saturating_add(header_height),
            area.width,
            state_height,
        ),
        content: Rect::new(
            area.x,
            area.y.saturating_add(header_height + state_height),
            area.width,
            body_height,
        ),
        footer: Rect::new(
            area.x,
            area.bottom().saturating_sub(footer_height),
            area.width,
            footer_height,
        ),
    }
}

fn render_header(
    area: Rect,
    buffer: &mut Buffer,
    heading: &ReviewHeading,
    snapshot: &ReviewMapSnapshot,
    theme: &AppTheme,
) {
    if area.is_empty() {
        return;
    }
    let style = Style::default()
        .fg(theme.text)
        .bg(theme.panel_alt)
        .add_modifier(Modifier::BOLD);
    buffer.set_style(area, style);
    let files = format!(
        "{} {} · ",
        snapshot.totals.files,
        if snapshot.totals.files == 1 {
            "file"
        } else {
            "files"
        }
    );
    let added = format!("+{}", snapshot.totals.additions);
    let removed = format!("−{}", snapshot.totals.deletions);
    let stats_width = width(&files) + width(&added) + 1 + width(&removed);
    let prefix_width = usize::from(area.width).saturating_sub(stats_width);
    let pane = if snapshot.chapters.is_some() {
        "Chapters"
    } else {
        "Review Map"
    };
    let prefix = truncate(&format!("{} · {pane}", heading.label()), prefix_width);
    buffer.set_stringn(area.x, area.y, &prefix, prefix_width, style);
    let mut x = area.x.saturating_add(prefix_width as u16);
    if x < area.right() {
        buffer.set_stringn(x, area.y, &files, usize::from(area.right() - x), style);
        x = x.saturating_add(width(&files) as u16);
    }
    if x < area.right() {
        buffer.set_stringn(
            x,
            area.y,
            &added,
            usize::from(area.right() - x),
            style.fg(theme.added_sign),
        );
        x = x.saturating_add(width(&added) as u16);
    }
    if x < area.right() {
        buffer.set_stringn(x, area.y, " ", 1, style);
        x = x.saturating_add(1);
    }
    if x < area.right() {
        buffer.set_stringn(
            x,
            area.y,
            &removed,
            usize::from(area.right() - x),
            style.fg(theme.removed_sign),
        );
    }
}

fn render_state(area: Rect, buffer: &mut Buffer, snapshot: &ReviewMapSnapshot, theme: &AppTheme) {
    if area.is_empty() {
        return;
    }
    let message = match &snapshot.chapters {
        Some(chapters) => format!(
            "AI chapters by {} · {}/{} reviewed{}",
            chapters.provider,
            chapters.reviewed,
            chapters.total,
            if chapters.tests_hidden {
                " · test chapters hidden"
            } else {
                ""
            }
        ),
        None => "Exact diff structure".to_owned(),
    };
    let message = message.as_str();
    let style = Style::default().fg(theme.muted).bg(theme.background);
    buffer.set_stringn(
        area.x.saturating_add(1),
        area.y,
        truncate(message, usize::from(area.width.saturating_sub(2))),
        usize::from(area.width.saturating_sub(2)),
        style,
    );
}

fn render_rows(area: Rect, buffer: &mut Buffer, snapshot: &ReviewMapSnapshot, theme: &AppTheme) {
    for (offset, row) in visible_rows(area, snapshot).into_iter().enumerate() {
        let y = area.y.saturating_add(offset as u16);
        let selected = snapshot.selected_id.as_deref() == Some(row.id());
        let background = if selected {
            theme.selected_hunk
        } else {
            theme.background
        };
        let base = Style::default().fg(theme.text).bg(background);
        buffer.set_style(Rect::new(area.x, y, area.width, 1), base);
        let marker = if selected { "›" } else { " " };
        match row {
            ReviewMapRow::Group {
                label,
                additions,
                deletions,
                expanded,
                ..
            } => {
                let fold = if *expanded { "▾" } else { "▸" };
                let stats = format!("+{additions} −{deletions}");
                let label = format!("{marker} {fold} {label}");
                render_row_with_stats(
                    area,
                    y,
                    buffer,
                    RowText {
                        label: &label,
                        stats: &stats,
                    },
                    base,
                    theme,
                );
            }
            ReviewMapRow::Chapter {
                title,
                why,
                kind,
                hunk_count,
                additions,
                deletions,
                expanded,
                reviewed,
                ..
            } => {
                let fold = if *expanded { "▾" } else { "▸" };
                let done = if *reviewed { "✓ " } else { "" };
                let hunks = if *hunk_count == 1 { "hunk" } else { "hunks" };
                let why = if why.is_empty() {
                    String::new()
                } else {
                    format!(" — {why}")
                };
                let label = format!(
                    "{marker} {fold} {done}{title} [{}] {hunk_count} {hunks}{why}",
                    kind.label()
                );
                let stats = format!("+{additions} −{deletions}");
                let style = if *reviewed {
                    base.fg(theme.muted)
                } else {
                    base.add_modifier(Modifier::BOLD)
                };
                render_row_with_stats(
                    area,
                    y,
                    buffer,
                    RowText {
                        label: &label,
                        stats: &stats,
                    },
                    style,
                    theme,
                );
            }
            ReviewMapRow::ChapterFile {
                path,
                hunks,
                additions,
                deletions,
                ..
            } => {
                let noun = if *hunks == 1 { "hunk" } else { "hunks" };
                let label = format!("{marker}     {path} · {hunks} {noun}");
                let stats = format!("+{additions} −{deletions}");
                render_row_with_stats(
                    area,
                    y,
                    buffer,
                    RowText {
                        label: &label,
                        stats: &stats,
                    },
                    base,
                    theme,
                );
            }
            ReviewMapRow::File {
                path,
                additions,
                deletions,
                reviewed,
                ..
            } => {
                let viewed = if *reviewed { "✓ " } else { "" };
                let label = format!("{marker}   {viewed}{path}");
                let stats = format!("+{additions} −{deletions}");
                render_row_with_stats(
                    area,
                    y,
                    buffer,
                    RowText {
                        label: &label,
                        stats: &stats,
                    },
                    base,
                    theme,
                );
            }
        }
    }
}

struct RowText<'a> {
    label: &'a str,
    stats: &'a str,
}

fn render_row_with_stats(
    area: Rect,
    y: u16,
    buffer: &mut Buffer,
    text: RowText<'_>,
    base: Style,
    theme: &AppTheme,
) {
    let RowText { label, stats } = text;
    let stats_width = width(stats);
    let prefix_width = usize::from(area.width).saturating_sub(stats_width + 1);
    let label_text = truncate(label, prefix_width);
    buffer.set_stringn(area.x, y, &label_text, prefix_width, base);
    if stats_width < usize::from(area.width) {
        let stats_x = area.right().saturating_sub(stats_width as u16);
        let (added, removed) = stats.split_once(' ').unwrap_or((stats, ""));
        buffer.set_stringn(stats_x, y, added, width(added), base.fg(theme.added_sign));
        buffer.set_stringn(
            stats_x.saturating_add(width(added) as u16 + 1),
            y,
            removed,
            width(removed),
            base.fg(theme.removed_sign),
        );
    }
}

fn render_footer(
    area: Rect,
    buffer: &mut Buffer,
    snapshot: &ReviewMapSnapshot,
    notice: Option<&str>,
    theme: &AppTheme,
) {
    if area.is_empty() {
        return;
    }
    let style = Style::default().fg(theme.muted).bg(theme.panel_alt);
    buffer.set_style(area, style);
    let progress = format!("{}% reviewed", snapshot.reviewed_percent);
    let help_width = usize::from(area.width).saturating_sub(width(&progress) + 1);
    buffer.set_stringn(
        area.x,
        area.y,
        truncate(
            notice.unwrap_or(if snapshot.chapters.is_some() {
                "Enter open chapter · v reviewed · T tests · / filter · M/L/P/C switch · Ctrl-Q code"
            } else {
                "Enter open · / filter · M/L/P/C switch · Ctrl-Q code"
            }),
            help_width,
        ),
        help_width,
        style,
    );
    if width(&progress) <= usize::from(area.width) {
        buffer.set_stringn(
            area.right().saturating_sub(width(&progress) as u16),
            area.y,
            &progress,
            width(&progress),
            style.fg(theme.text),
        );
    }
}

fn visible_rows(area: Rect, snapshot: &ReviewMapSnapshot) -> Vec<&ReviewMapRow> {
    let height = usize::from(area.height);
    if height == 0 || snapshot.rows.is_empty() {
        return Vec::new();
    }
    let selected = snapshot
        .selected_id
        .as_deref()
        .and_then(|id| snapshot.rows.iter().position(|row| row.id() == id))
        .unwrap_or_default();
    let start = selected.saturating_add(1).saturating_sub(height);
    snapshot.rows.iter().skip(start).take(height).collect()
}

fn width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

fn truncate(value: &str, maximum: usize) -> String {
    if width(value) <= maximum {
        return value.to_owned();
    }
    if maximum == 0 {
        return String::new();
    }
    let ellipsis = if maximum >= 1 { "…" } else { "" };
    let target = maximum.saturating_sub(width(ellipsis));
    let mut output = String::new();
    for character in value.chars() {
        let candidate = format!("{output}{character}");
        if width(&candidate) > target {
            break;
        }
        output.push(character);
    }
    output.push_str(ellipsis);
    output
}
