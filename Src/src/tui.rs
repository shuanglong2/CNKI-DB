use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::error::Result;
use crate::logbuf;
use crate::store::{self, Db, QueueItem, QueueKind, SYNC_MD, SYNC_NOPDF};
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
        let meta = store::queue(&db, QueueKind::Meta)?;
        let pdf = store::queue(&db, QueueKind::Pdf)?;
        let mineru = store::queue(&db, QueueKind::Mineru)?;
        let paused = store::is_paused(&db)?;
        let logs = logbuf::snapshot();
        terminal.draw(|frame| {
            draw(frame, &journals, &meta, &pdf, &mineru, paused, &logs, &form, selected);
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
                    KeyCode::Char('i') => {
                        if let Some(row) = journals.get(selected) {
                            worker::request_scan(row.navi_url.clone(), None);
                            logbuf::line("已安排增量扫描");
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
                    logbuf::line("已添加期刊, 按 f 指定年份全量扫描, 或 i 增量扫描");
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
            worker::request_scan(form.navi_url.clone(), Some((from_year, to_year)));
            let span = if from_year == to_year {
                format!("{from_year}")
            } else {
                format!("{from_year}-{to_year}")
            };
            logbuf::line(format!("已安排全量扫描 {span}"));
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
    journals: &[store::JournalRow],
    meta: &(i64, Vec<QueueItem>),
    pdf: &(i64, Vec<QueueItem>),
    mineru: &(i64, Vec<QueueItem>),
    paused: bool,
    logs: &[String],
    form: &Form,
    selected: usize,
) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(8),
            Constraint::Min(8),
            Constraint::Length(6),
            Constraint::Length(2),
        ])
        .split(area);
    let state = if paused { "同步已暂停" } else { "同步进行中" };
    frame.render_widget(Line::from(format!("CNKI-DB  {state}")), chunks[0]);
    let mut state = ListState::default();
    if !journals.is_empty() {
        state.select(Some(selected));
    }
    let items: Vec<ListItem> = if journals.is_empty() {
        vec![ListItem::new("还没有期刊. 按 a 粘贴导航链接")]
    } else {
        journals
            .iter()
            .map(|row| {
                let title = if row.name.is_empty() {
                    clip(&row.navi_url, 42)
                } else {
                    row.name.clone()
                };
                let code = if row.pykm.is_empty() { "待扫描" } else { row.pykm.as_str() };
                let failed = if row.failed > 0 {
                    format!("  失败 {}", row.failed)
                } else {
                    String::new()
                };
                ListItem::new(format!("{title}  {code}  {} 篇  入库 {}{failed}", row.total, row.stored))
            })
            .collect()
    };
    let list = List::new(items)
        .block(Block::bordered().title("期刊"))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, chunks[1], &mut state);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(34),
            Constraint::Percentage(33),
            Constraint::Percentage(33),
        ])
        .split(chunks[2]);
    render_queue(frame, columns[0], "获取元数据", meta, "没有等待题录的论文");
    render_queue(frame, columns[1], "下载 PDF", pdf, "没有等待下载的论文");
    render_queue(frame, columns[2], "MinerU 转 Markdown", mineru, "没有等待转换的论文");
    let log_text = if logs.is_empty() {
        "日志会显示在这里".to_string()
    } else {
        logs.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev().cloned().collect::<Vec<_>>().join("\n")
    };
    frame.render_widget(
        Paragraph::new(log_text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title("日志")),
        chunks[3],
    );
    frame.render_widget(
        Paragraph::new("a 添加  f 指定年份全量  i 增量扫描  s 暂停或继续  r 重试失败  d 删除  q 退出")
            .wrap(Wrap { trim: false }),
        chunks[4],
    );
    if form.active {
        let popup = centered(area, 72, 5);
        frame.render_widget(Clear, popup);
        let (title, placeholder) = match form.kind {
            FormKind::Journal => ("期刊导航链接", "粘贴 https://navi.cnki.net/knavi/detail?p=..."),
            FormKind::Years => ("全量扫描年份", "2024 或 2018-2024"),
        };
        let body = if form.text.is_empty() {
            placeholder.to_string()
        } else {
            form.text.clone()
        };
        frame.render_widget(
            Paragraph::new(body)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(title)),
            popup,
        );
    }
}

fn render_queue(frame: &mut Frame, area: Rect, title: &str, queue: &(i64, Vec<QueueItem>), empty: &str) {
    let items: Vec<ListItem> = if queue.1.is_empty() {
        vec![ListItem::new(empty)]
    } else {
        queue.1.iter().map(|item| ListItem::new(queue_line(item))).collect()
    };
    let list = List::new(items).block(Block::bordered().title(format!("{title} ({})", queue.0)));
    frame.render_widget(list, area);
}

fn queue_line(item: &QueueItem) -> String {
    let mark = if item.busy { "*" } else { " " };
    let mut line = format!("{mark}{}-{} {}", item.year, item.issue, clip(&item.title, 28));
    if item.sync == SYNC_MD {
        line.push_str("  待入库");
    }
    if item.sync == SYNC_NOPDF && item.error.is_empty() {
        line.push_str("  无 PDF");
    }
    if !item.error.is_empty() {
        line.push(' ');
        line.push_str(&clip(&item.error, 20));
    }
    line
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
    out.push_str("...");
    out
}
