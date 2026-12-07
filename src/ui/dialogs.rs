use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use unicode_width::UnicodeWidthStr;

use super::themes::AppTheme;

pub const AGENT_SKILL_PROMPT: &str = "Load the ramo skill and use it for this review. Run `ramo skill path` to get the native skill path.";

pub fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x.saturating_add(area.width.saturating_sub(width) / 2),
        area.y
            .saturating_add(area.height.saturating_sub(height) / 2),
        width,
        height,
    )
}

pub fn help_text(can_refresh: bool) -> String {
    let quit = if can_refresh {
        ("r / q", "reload / quit")
    } else {
        ("q", "quit")
    };
    let navigation: &[(&str, &str)] = &[
        ("j / k, ↑ / ↓", "previous / next line"),
        ("h / l", "focus left / right"),
        ("W / B", "next / previous symbol on the line"),
        ("Space / f", "page down"),
        ("b", "page up"),
        ("Shift+Space", "page up"),
        ("d / u / ^D / ^U", "half page down / up"),
        ("[ / ]", "previous / next hunk"),
        (", / .", "previous / next file"),
        ("{ / }", "previous / next comment"),
        ("← / →", "scroll code (Shift = faster)"),
        ("gg / G", "top / bottom"),
    ];
    let view: &[(&str, &str)] = &[
        ("1 / 2 / 0", "split / stack / auto"),
        ("s / t", "sidebar / theme selector"),
        ("i / z", "AI notes / unchanged context"),
        ("T", "compact test files"),
        ("a", "ask AI (again to follow up)"),
        ("o", "jump to the AI answer"),
        ("P", "read the PR description"),
        ("L", "read the Linear ticket"),
        ("C", "chat about this pull request"),
        ("M / L / P / C", "switch between map, ticket, PR body, chat"),
        ("Ctrl-Q", "back to the code from any of them"),
        ("v / T (chapters)", "mark chapter reviewed / hide tests"),
        ("PgUp / PgDn", "scroll the chat transcript"),
        ("v", "toggle file viewed (remembered)"),
        ("Enter", "expand / un-view compact file"),
        ("A", "agent skill setup"),
        ("n / w / m", "numbers / wrap / hunk headers"),
        ("e", "open file in editor"),
        ("K", "hover (language server)"),
        ("gd / gr", "go to definition / references"),
        ("underline", "symbol gd / gr / K use"),
    ];
    let review: &[(&str, &str)] = &[
        ("/", "focus file filter"),
        ("V", "select lines"),
        ("y", "copy selection as plain code"),
        ("Y", "copy selection with - / + markers"),
        ("c", "create review note"),
        ("Enter", "save note"),
        ("Shift+Enter", "newline in note"),
        ("Ctrl-S", "save note"),
        ("Ctrl-T", "send note to tmux"),
        ("Ctrl-A / Ctrl-E", "start / end of line"),
        ("Ctrl-U / Ctrl-K", "kill to start / end"),
        ("Ctrl-W", "delete previous word"),
        ("Tab", "toggle files/filter focus"),
        ("?", "close help"),
        quit,
    ];
    let sections = [
        ("Navigation", navigation),
        ("View", view),
        ("Review", review),
    ];
    let pad = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .map(|(key, _)| key.width())
        .max()
        .unwrap_or(0)
        + 2;
    let mut text = String::new();
    for (index, (title, rows)) in sections.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(title);
        text.push('\n');
        for (key, description) in *rows {
            text.push_str(key);
            for _ in key.width()..pad {
                text.push(' ');
            }
            text.push_str(description);
            text.push('\n');
        }
    }
    text.pop();
    text
}

#[derive(Debug, Clone)]
pub struct ThemeSelection {
    ids: Vec<&'static str>,
    original: String,
    selected: usize,
}

impl ThemeSelection {
    pub fn new(ids: Vec<&'static str>, current: &str) -> Self {
        let selected = ids.iter().position(|id| *id == current).unwrap_or(0);
        Self {
            ids,
            original: current.to_owned(),
            selected,
        }
    }

    pub fn move_by(&mut self, delta: i32) {
        if self.ids.is_empty() {
            return;
        }
        self.selected =
            (self.selected as i64 + i64::from(delta)).rem_euclid(self.ids.len() as i64) as usize;
    }

    pub fn preview_id(&self) -> &str {
        self.ids
            .get(self.selected)
            .copied()
            .unwrap_or(&self.original)
    }

    pub fn cancel_id(&self) -> &str {
        &self.original
    }

    pub fn confirm_id(&self) -> &str {
        self.preview_id()
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn ids(&self) -> &[&'static str] {
        &self.ids
    }
}

pub enum DialogOverlay<'a> {
    Help {
        theme: &'a AppTheme,
        can_refresh: bool,
    },
    AgentSkill {
        theme: &'a AppTheme,
    },
    Theme {
        theme: &'a AppTheme,
        ids: &'a [&'a str],
        selected: usize,
    },
    Save {
        theme: &'a AppTheme,
    },
    Note {
        theme: &'a AppTheme,
        text: &'a str,
    },
    Ask {
        theme: &'a AppTheme,
        text: &'a str,
    },
    Tmux {
        theme: &'a AppTheme,
        panes: &'a [crate::tmux::TmuxPane],
        selected: usize,
    },
    Publish {
        theme: &'a AppTheme,
        number: u64,
        count: usize,
    },
    Verdict {
        theme: &'a AppTheme,
        self_authored: bool,
        body: &'a str,
    },
    OverallComment {
        theme: &'a AppTheme,
        text: &'a str,
    },
    Message {
        theme: &'a AppTheme,
        title: &'a str,
        body: &'a str,
    },
    Hover {
        theme: &'a AppTheme,
        text: &'a str,
        scroll: usize,
    },
    References {
        theme: &'a AppTheme,
        title: &'a str,
        entries: &'a [(String, String)],
        selected: usize,
    },
}

impl<'a> DialogOverlay<'a> {
    pub fn help(theme: &'a AppTheme, can_refresh: bool) -> Self {
        Self::Help { theme, can_refresh }
    }
    pub fn agent_skill(theme: &'a AppTheme) -> Self {
        Self::AgentSkill { theme }
    }
    pub fn theme(theme: &'a AppTheme, ids: &'a [&'a str], selected: usize) -> Self {
        Self::Theme {
            theme,
            ids,
            selected,
        }
    }
    pub fn save(theme: &'a AppTheme) -> Self {
        Self::Save { theme }
    }
    pub fn note(theme: &'a AppTheme, text: &'a str) -> Self {
        Self::Note { theme, text }
    }
    pub fn ask(theme: &'a AppTheme, text: &'a str) -> Self {
        Self::Ask { theme, text }
    }
    pub fn tmux(theme: &'a AppTheme, panes: &'a [crate::tmux::TmuxPane], selected: usize) -> Self {
        Self::Tmux {
            theme,
            panes,
            selected,
        }
    }
    pub fn publish(theme: &'a AppTheme, number: u64, count: usize) -> Self {
        Self::Publish {
            theme,
            number,
            count,
        }
    }
    pub fn verdict(theme: &'a AppTheme, self_authored: bool, body: &'a str) -> Self {
        Self::Verdict {
            theme,
            self_authored,
            body,
        }
    }
    pub fn overall_comment(theme: &'a AppTheme, text: &'a str) -> Self {
        Self::OverallComment { theme, text }
    }
    pub fn message(theme: &'a AppTheme, title: &'a str, body: &'a str) -> Self {
        Self::Message { theme, title, body }
    }
    /// Language-server hover text, scrolled `scroll` wrapped lines down.
    pub fn hover(theme: &'a AppTheme, text: &'a str, scroll: usize) -> Self {
        Self::Hover {
            theme,
            text,
            scroll,
        }
    }
    /// `entries` are `(path:line, snippet)` pairs.
    pub fn references(
        theme: &'a AppTheme,
        title: &'a str,
        entries: &'a [(String, String)],
        selected: usize,
    ) -> Self {
        Self::References {
            theme,
            title,
            entries,
            selected,
        }
    }
}

impl Widget for DialogOverlay<'_> {
    fn render(self, area: Rect, buffer: &mut Buffer) {
        match self {
            Self::Help { theme, can_refresh } => {
                let text = help_text(can_refresh);
                let height = (text.lines().count() as u16).saturating_add(2);
                let dialog = centered_rect(74, height, area);
                render_dialog(dialog, buffer, theme, "Controls help", text);
            }
            Self::AgentSkill { theme } => render_dialog(
                centered_rect(78, 11, area),
                buffer,
                theme,
                "Agent skill",
                format!(
                    "{}\n\ny / Enter copy   Esc close",
                    AGENT_SKILL_PROMPT.replace("review. Run", "review.\n\nRun")
                ),
            ),
            Self::Theme {
                theme,
                ids,
                selected,
            } => {
                let dialog = centered_rect(48, (ids.len() as u16).saturating_add(4).min(22), area);
                let visible = usize::from(dialog.height.saturating_sub(2));
                let lines = ids
                    .iter()
                    .enumerate()
                    .skip(windowed_start(ids.len(), selected, visible))
                    .take(visible)
                    .map(|(index, id)| {
                        let marker = if index == selected { "› " } else { "  " };
                        Line::from(vec![
                            Span::styled(marker, Style::default().fg(theme.accent)),
                            Span::styled((*id).to_owned(), Style::default().fg(theme.text)),
                        ])
                    })
                    .collect::<Vec<_>>();
                render_lines(dialog, buffer, theme, "Theme", lines);
            }
            Self::Save { theme } => render_dialog(
                centered_rect(58, 8, area),
                buffer,
                theme,
                "Save view preferences?",
                "Enter/s save   q discard   n never ask   Esc cancel".into(),
            ),
            Self::Note { theme, text } => render_dialog(
                centered_rect(68, 12, area),
                buffer,
                theme,
                "Review note",
                format!(
                    "{text}\n\nEnter save   Shift+Enter newline\nCtrl-S save   Ctrl-T send   Esc cancel"
                ),
            ),
            Self::Ask { theme, text } => render_dialog(
                centered_rect(68, 12, area),
                buffer,
                theme,
                "Ask AI",
                format!("{text}\n\nEnter ask   Shift+Enter newline\nCtrl-S ask   Esc cancel"),
            ),
            Self::Tmux {
                theme,
                panes,
                selected,
            } => {
                let dialog =
                    centered_rect(82, (panes.len() as u16).saturating_add(5).min(22), area);
                let visible = usize::from(dialog.height.saturating_sub(4));
                let mut lines = vec![
                    Line::from("Enter send   Esc cancel".to_owned()),
                    Line::from("j/k move   g/G first/last".to_owned()),
                ];
                lines.extend(
                    panes
                        .iter()
                        .enumerate()
                        .skip(windowed_start(panes.len(), selected, visible))
                        .take(visible)
                        .map(|(index, pane)| {
                            let marker = if index == selected { "› " } else { "  " };
                            Line::from(vec![
                                Span::styled(marker, Style::default().fg(theme.accent)),
                                Span::styled(pane.label.clone(), Style::default().fg(theme.text)),
                            ])
                        }),
                );
                render_lines(dialog, buffer, theme, "Send to tmux", lines);
            }
            Self::Publish {
                theme,
                number,
                count,
            } => {
                let question = if count == 0 {
                    format!("Submit a review to GitHub PR #{number} with no inline comments?")
                } else {
                    format!("Publish {count} comments to GitHub PR #{number}?")
                };
                render_dialog(
                    centered_rect(72, 8, area),
                    buffer,
                    theme,
                    "Publish review?",
                    format!("{question}\n\ny publish   n/Esc keep reviewing   d discard and quit"),
                );
            }
            Self::Verdict {
                theme,
                self_authored,
                body,
            } => {
                let choices = if self_authored {
                    "c Comment only"
                } else {
                    "c Comment only   a Approve   r Request changes"
                };
                render_dialog(
                    centered_rect(78, 12, area),
                    buffer,
                    theme,
                    "Submit GitHub review",
                    format!(
                        "{choices}\no Edit overall comment   Esc keep reviewing\n\nOverall comment:\n{body}"
                    ),
                );
            }
            Self::OverallComment { theme, text } => render_dialog(
                centered_rect(72, 14, area),
                buffer,
                theme,
                "Overall comment",
                format!("{text}\n\nEnter/Ctrl-S save   Shift+Enter newline   Esc cancel"),
            ),
            Self::Message { theme, title, body } => render_dialog(
                centered_rect(72, 10, area),
                buffer,
                theme,
                title,
                format!("{body}\n\nEnter/Esc close"),
            ),
            Self::Hover {
                theme,
                text,
                scroll,
            } => {
                let width = area.width.saturating_sub(4).clamp(20, 96);
                let inner = usize::from(width.saturating_sub(2)).max(1);
                let wrapped: usize = text
                    .lines()
                    .map(|line| UnicodeWidthStr::width(line).div_ceil(inner).max(1))
                    .sum();
                let height = (wrapped as u16)
                    .saturating_add(3)
                    .min(area.height.saturating_sub(2).max(5));
                let dialog = centered_rect(width, height, area);
                let mut lines: Vec<Line<'static>> = text
                    .lines()
                    .map(|line| Line::from(line.to_owned()))
                    .collect();
                lines.push(Line::from(Span::styled(
                    "j/k scroll   K/Esc close",
                    Style::default().fg(theme.muted),
                )));
                Clear.render(dialog, buffer);
                Paragraph::new(lines)
                    .block(dialog_block(theme, "Hover"))
                    .wrap(Wrap { trim: false })
                    .scroll((u16::try_from(scroll).unwrap_or(u16::MAX), 0))
                    .render(dialog, buffer);
            }
            Self::References {
                theme,
                title,
                entries,
                selected,
            } => {
                let width = area.width.saturating_sub(4).clamp(20, 110);
                let dialog = centered_rect(
                    width,
                    (entries.len() as u16).saturating_add(3).min(24),
                    area,
                );
                let visible = usize::from(dialog.height.saturating_sub(3));
                let mut lines: Vec<Line<'static>> = entries
                    .iter()
                    .enumerate()
                    .skip(windowed_start(entries.len(), selected, visible))
                    .take(visible)
                    .map(|(index, (location, snippet))| {
                        let marker = if index == selected { "› " } else { "  " };
                        Line::from(vec![
                            Span::styled(marker, Style::default().fg(theme.accent)),
                            Span::styled(location.clone(), Style::default().fg(theme.text)),
                            Span::raw("  "),
                            Span::styled(snippet.clone(), Style::default().fg(theme.muted)),
                        ])
                    })
                    .collect();
                lines.push(Line::from(Span::styled(
                    "j/k move   Enter open   Esc close",
                    Style::default().fg(theme.muted),
                )));
                Clear.render(dialog, buffer);
                Paragraph::new(lines)
                    .block(dialog_block(theme, title))
                    .render(dialog, buffer);
            }
        }
    }
}

fn windowed_start(len: usize, selected: usize, visible: usize) -> usize {
    if visible >= len {
        return 0;
    }
    selected
        .saturating_sub(visible / 2)
        .min(len.saturating_sub(visible))
}

fn render_dialog(area: Rect, buffer: &mut Buffer, theme: &AppTheme, title: &str, text: String) {
    let lines = text
        .lines()
        .map(|line| Line::from(line.to_owned()))
        .collect::<Vec<_>>();
    render_lines(area, buffer, theme, title, lines);
}

fn render_lines(
    area: Rect,
    buffer: &mut Buffer,
    theme: &AppTheme,
    title: &str,
    lines: Vec<Line<'static>>,
) {
    Clear.render(area, buffer);
    Paragraph::new(lines)
        .block(dialog_block(theme, title))
        .wrap(Wrap { trim: false })
        .render(area, buffer);
}

fn dialog_block<'a>(theme: &AppTheme, title: &str) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(theme.note_title_text)
                .bg(theme.note_title_background)
                .add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(theme.note_border))
        .style(Style::default().fg(theme.text).bg(theme.note_background))
}
