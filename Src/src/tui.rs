use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::error::Result;
use crate::lane::{self, LaneView};
use crate::logbuf;
use crate::store::{self, Db, FailItem, JournalRow, Totals};
use crate::worker;

enum FormKind {
    Journal,
    Years,
}

struct Form {
    active: bool,
    kind: FormKind,
    text: String,
    navi_url: String,
}

pub async fn run(db: Db) -> Result<()> {
    let _restore = Restore;
    let mut terminal = ratatui::init();
    let mut selected = 0usize;
    let mut form = Form {
        active: false,
        kind: FormKind::Journal,
        text: String::new(),
        navi_url: String::new(),
    };
    loop {
        let journals = store::journals(&db)?;
        if journals.is_empty() {
            selected = 0;
        } else if selected >= journals.len() {
            selected = journals.len() - 1;
        }
        let totals = store::totals(&db).unwrap_or(Totals {
            papers: 0,
            waiting_meta: 0,
            waiting_pdf: 0,
            waiting_mineru: 0,
            stored: 0,
            failed: 0,
        });
        let failures = store::recent_failures(&db, 12).unwrap_or_default();
        let lanes = lane::snapshot();
        let batch = lane::batch();
        let paused = store::is_paused(&db)?;
        let logs = logbuf::snapshot();
        terminal.draw(|frame| {
            draw(
                frame,
                &journals,
                &totals,
                &failures,
                &lanes,
                &batch,
                paused,
                &logs,
                &form,
                selected,
            );
        })?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        match event::read()? {
            Event::Paste(text) if form.active => push_url(&mut form, &text),
            Event::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    break;
                }
                if form.active {
                    match key.code {
                        KeyCode::Esc => form.active = false,
                        KeyCode::Backspace => {
                            form.text.pop();
                        }
                        KeyCode::Enter => submit(&db, &mut form),
                        KeyCode::Char(ch) => push_char(&mut form, ch),
                        _ => {}
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('a') => {
                        form.active = true;
                        form.kind = FormKind::Journal;
                        form.text.clear();
                    }
                    KeyCode::Char('s') => {
                        let next = !paused;
                        store::set_paused(&db, next)?;
                        logbuf::line(if next { "同步已暂停" } else { "开始同步" });
                    }
                    KeyCode::Char('f') => {
                        if let Some(row) = journals.get(selected) {
                            form.active = true;
                            form.kind = FormKind::Years;
                            form.text.clear();
                            form.navi_url = row.navi_url.clone();
                        }
                    }
                    KeyCode::Char('r') => {
                        store::clear_errors(&db)?;
                        logbuf::line("失败任务已重新排队");
                    }
                    KeyCode::Char('d') => {
                        if let Some(row) = journals.get(selected) {
                            let label = if row.name.is_empty() {
                                row.navi_url.clone()
                            } else {
                                row.name.clone()
                            };
                            store::delete_journal(&db, &row.navi_url)?;
                            logbuf::line(format!("已删除 {label}"));
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        if selected + 1 < journals.len() {
                            selected += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn submit(db: &Db, form: &mut Form) {
    match form.kind {
        FormKind::Journal => {
            let url = extract_url(&form.text);
            if url.is_empty() {
                logbuf::line("请粘贴期刊导航链接");
                return;
            }
            match store::add_journal(db, &url) {
                Ok(()) => {
                    logbuf::line("已添加期刊, 按 f 指定年份扫描");
                    form.active = false;
                    form.text.clear();
                }
                Err(err) => logbuf::line(err.to_string()),
            }
        }
        FormKind::Years => {
            let Some((from_year, to_year)) = parse_years(&form.text) else {
                logbuf::line("年份写成 2024 或 2018-2024");
                return;
            };
            worker::request_scan(form.navi_url.clone(), (from_year, to_year));
            let span = if from_year == to_year {
                format!("{from_year}")
            } else {
                format!("{from_year}-{to_year}")
            };
            logbuf::line(format!("已安排扫描 {span}"));
            form.active = false;
            form.text.clear();
        }
    }
}

fn parse_years(text: &str) -> Option<(i32, i32)> {
    let years = text
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<i32>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    let (from_year, to_year) = match years.as_slice() {
        [year] => (*year, *year),
        [from_year, to_year] => (*from_year, *to_year),
        _ => return None,
    };
    if !(1900..=2100).contains(&from_year) || !(1900..=2100).contains(&to_year) {
        return None;
    }
    if from_year <= to_year {
        Some((from_year, to_year))
    } else {
        Some((to_year, from_year))
    }
}

fn push_char(form: &mut Form, ch: char) {
    let limit = match form.kind {
        FormKind::Journal => 1000,
        FormKind::Years => 24,
    };
    if form.text.chars().count() >= limit {
        return;
    }
    if matches!(form.kind, FormKind::Years) && !(ch.is_ascii_digit() || matches!(ch, '-' | ' ' | '~' | ',')) {
        return;
    }
    form.text.push(ch);
}

fn push_url(form: &mut Form, text: &str) {
    for ch in text.chars() {
        if !ch.is_control() {
            push_char(form, ch);
        }
    }
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

fn draw(
    frame: &mut Frame,
    journals: &[JournalRow],
    totals: &Totals,
    failures: &[FailItem],
    lanes: &[LaneView],
    batch: &str,
    paused: bool,
    logs: &[String],
    form: &Form,
    selected: usize,
) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(14),
            Constraint::Length(8),
            Constraint::Length(1),
        ])
        .split(area);
    frame.render_widget(header(paused, totals), rows[0]);
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(rows[1]);
    draw_journals(frame, body[0], journals, selected);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(12), Constraint::Min(3)])
        .split(body[1]);
    draw_lanes(frame, right[0], lanes, batch);
    draw_failures(frame, right[1], failures, totals.failed);
    let log_text = if logs.is_empty() {
        "日志会显示在这里".to_string()
    } else {
        logs.iter().rev().take(6).collect::<Vec<_>>().into_iter().rev().cloned().collect::<Vec<_>>().join("\n")
    };
    frame.render_widget(
        Paragraph::new(log_text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("日志")),
        rows[2],
    );
    frame.render_widget(keys(), rows[3]);
    if form.active {
        draw_form(frame, area, form);
    }
}

fn header(paused: bool, totals: &Totals) -> Line<'static> {
    let (state, color) = if paused {
        ("已暂停", Color::Yellow)
    } else {
        ("进行中", Color::Green)
    };
    Line::from(vec![
        Span::styled(" CNKI-DB ", Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(state, Style::default().fg(color).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  目录 {}  ", totals.papers), Style::default().fg(Color::White)),
        Span::styled(format!("题录 {}  ", totals.waiting_meta), Style::default().fg(Color::Cyan)),
        Span::styled(format!("PDF {}  ", totals.waiting_pdf), Style::default().fg(Color::Blue)),
        Span::styled(format!("转换 {}  ", totals.waiting_mineru), Style::default().fg(Color::Magenta)),
        Span::styled(format!("入库 {}  ", totals.stored), Style::default().fg(Color::Green)),
        Span::styled(format!("失败 {}", totals.failed), Style::default().fg(if totals.failed > 0 { Color::Red } else { Color::DarkGray })),
    ])
}

fn draw_journals(frame: &mut Frame, area: Rect, journals: &[JournalRow], selected: usize) {
    let mut state = ListState::default();
    if !journals.is_empty() {
        state.select(Some(selected));
    }
    let items: Vec<ListItem> = if journals.is_empty() {
        vec![ListItem::new(Span::styled("还没有期刊, 按 a 粘贴导航链接", Style::default().fg(Color::DarkGray)))]
    } else {
        journals.iter().map(journal_line).collect()
    };
    let list = List::new(items)
        .block(Block::bordered().title("期刊"))
        .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black));
    frame.render_stateful_widget(list, area, &mut state);
}

fn journal_line(row: &JournalRow) -> ListItem<'static> {
    let title = if row.name.is_empty() {
        clip(&row.navi_url, 18)
    } else {
        clip(&row.name, 18)
    };
    let code = if row.pykm.is_empty() { "待扫描".to_string() } else { row.pykm.clone() };
    let failed = if row.failed > 0 {
        Span::styled(format!("  失败 {}", row.failed), Style::default().fg(Color::Red))
    } else {
        Span::raw("")
    };
    ListItem::new(Line::from(vec![
        Span::styled(format!("{title:<18} "), Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("{code:<6} "), Style::default().fg(Color::Cyan)),
        Span::raw(format!("{}  {}/{}  ", bar(row.stored, row.total), row.stored, row.total)),
        failed,
    ]))
}

fn draw_lanes(frame: &mut Frame, area: Rect, lanes: &[LaneView], batch: &str) {
    let mut lines = Vec::new();
    if lanes.is_empty() {
        lines.push(Line::from(Span::styled("下载通道还没有启动", Style::default().fg(Color::DarkGray))));
    }
    for lane in lanes {
        let (mark, color) = if lane.phase == "空闲" {
            ("·", Color::DarkGray)
        } else {
            ("●", Color::Green)
        };
        let school = if lane.school.is_empty() { "未登录".to_string() } else { clip(&lane.school, 8) };
        let work = if lane.paper.is_empty() {
            lane.phase.clone()
        } else {
            format!("{}  {}  {}", lane.phase, lane.paper, clip(&lane.title, 18))
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{mark} {:>2}  ", lane.index), Style::default().fg(color)),
            Span::styled(format!("{:<10} ", lane.finger), Style::default().fg(Color::Cyan)),
            Span::styled(format!("{school:<8} "), Style::default().fg(Color::Yellow)),
            Span::raw(work),
        ]));
    }
    let mineru = if batch.is_empty() { "MinerU 空闲".to_string() } else { batch.to_string() };
    lines.push(Line::from(Span::styled(mineru, Style::default().fg(Color::Magenta))));
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(format!("{} 路下载", lane::LANES))),
        area,
    );
}

fn draw_failures(frame: &mut Frame, area: Rect, failures: &[FailItem], total: i64) {
    let items: Vec<ListItem> = if failures.is_empty() {
        vec![ListItem::new(Span::styled("没有失败", Style::default().fg(Color::DarkGray)))]
    } else {
        failures
            .iter()
            .map(|item| {
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{}  ", item.paper_id), Style::default().fg(Color::Red)),
                    Span::raw(format!("{}  ", clip(&item.title, 16))),
                    Span::styled(clip(&item.error, 28), Style::default().fg(Color::DarkGray)),
                ]))
            })
            .collect()
    };
    let list = List::new(items).block(Block::bordered().title(format!("失败 {total}")));
    frame.render_widget(list, area);
}

fn keys() -> Line<'static> {
    let hint = Style::default().fg(Color::DarkGray);
    let key = Style::default().fg(Color::White).add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::styled(" a ", key),
        Span::styled("添加", hint),
        Span::styled("  f ", key),
        Span::styled("扫描年份", hint),
        Span::styled("  s ", key),
        Span::styled("暂停", hint),
        Span::styled("  r ", key),
        Span::styled("重试", hint),
        Span::styled("  d ", key),
        Span::styled("删除", hint),
        Span::styled("  ↑↓ ", key),
        Span::styled("选择", hint),
        Span::styled("  q ", key),
        Span::styled("退出", hint),
    ])
}

fn draw_form(frame: &mut Frame, area: Rect, form: &Form) {
    let popup = centered(area, 72, 7);
    frame.render_widget(Clear, popup);
    let (title, hint) = match form.kind {
        FormKind::Journal => ("添加期刊", "粘贴 https://navi.cnki.net/knavi/detail?p=...   Enter 确认, Esc 取消"),
        FormKind::Years => ("扫描年份", "2024 或 2018-2024. 没扫过是全量, 扫过只补新论文   Enter 确认, Esc 取消"),
    };
    let input = if form.text.is_empty() {
        "█".to_string()
    } else {
        format!("{}█", form.text)
    };
    let body = vec![
        Line::from(Span::styled(input, Style::default().fg(Color::Cyan))),
        Line::from(""),
        Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))),
    ];
    frame.render_widget(
        Paragraph::new(body).wrap(Wrap { trim: false }).block(Block::bordered().title(title)),
        popup,
    );
}

fn bar(done: i64, total: i64) -> String {
    const WIDTH: usize = 10;
    if total <= 0 {
        return "░".repeat(WIDTH);
    }
    let fill = ((done.max(0) as usize) * WIDTH / total as usize).min(WIDTH);
    format!("{}{}", "█".repeat(fill), "░".repeat(WIDTH - fill))
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn extract_url(text: &str) -> String {
    let text = text.trim();
    let start = text.find("https://").or_else(|| text.find("http://"));
    let Some(start) = start else {
        return text.to_string();
    };
    let rest = &text[start..];
    let end = rest
        .find(|ch: char| ch.is_whitespace() || ch == ')' || ch == ']' || ch == '>')
        .unwrap_or(rest.len());
    rest[..end].trim_end_matches('.').to_string()
}

fn clip(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
