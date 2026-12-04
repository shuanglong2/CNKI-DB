use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::error::Result;
use crate::logbuf;
use crate::store::{self, Db};

struct Form {
    active: bool,
    field: usize,
    pykm: String,
    name: String,
    year_from: String,
    year_to: String,
}

pub async fn run(db: Db) -> Result<()> {
    let _restore = Restore;
    let mut terminal = ratatui::init();
    let mut selected = 0usize;
    let mut form = Form {
        active: false,
        field: 0,
        pykm: String::new(),
        name: String::new(),
        year_from: String::new(),
        year_to: String::new(),
    };
    loop {
        let subs = store::subscriptions(&db)?;
        if subs.is_empty() {
            selected = 0;
        } else if selected >= subs.len() {
            selected = subs.len() - 1;
        }
        let jobs = store::jobs(&db)?;
        let paused = store::is_paused(&db)?;
        let logs = logbuf::snapshot();
        terminal.draw(|frame| draw(frame, &subs, &jobs, paused, &logs, &form, selected))?;
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if form.active {
            match key.code {
                KeyCode::Esc => form.active = false,
                KeyCode::Tab | KeyCode::Down => form.field = (form.field + 1) % 4,
                KeyCode::Up => form.field = (form.field + 3) % 4,
                KeyCode::Backspace => {
                    current_field(&mut form).pop();
                }
                KeyCode::Enter => {
                    match store::add_subscription(
                        &db,
                        &form.pykm,
                        &form.name,
                        parse_year(&form.year_from),
                        parse_year(&form.year_to),
                    ) {
                        Ok(()) => {
                            logbuf::line(format!("已订阅 {} {}", form.pykm, form.name));
                            form.active = false;
                        }
                        Err(err) => logbuf::line(err.to_string()),
                    }
                }
                KeyCode::Char(ch) => push_field(&mut form, ch),
                _ => {}
            }
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Char('s') => {
                let next = !paused;
                store::set_paused(&db, next)?;
                logbuf::line(if next { "已暂停" } else { "开始同步" });
            }
            KeyCode::Char('a') => {
                form = Form {
                    active: true,
                    field: 0,
                    pykm: String::new(),
                    name: String::new(),
                    year_from: String::new(),
                    year_to: String::new(),
                };
            }
            KeyCode::Char('d') => {
                if let Some(row) = subs.get(selected) {
                    store::delete_subscription(&db, &row.pykm)?;
                    logbuf::line(format!("已删除订阅 {}", row.pykm));
                }
            }
            KeyCode::Char('f') => {
                store::retry_failed(&db)?;
                logbuf::line("失败任务已重新排队");
            }
            KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                if selected + 1 < subs.len() {
                    selected += 1;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

fn draw(
    frame: &mut Frame,
    subs: &[store::SubRow],
    jobs: &[store::JobRow],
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
            Constraint::Min(6),
            Constraint::Length(1),
            Constraint::Length(8),
        ])
        .split(area);
    let state = if paused { "已暂停" } else { "同步中" };
    frame.render_widget(Line::from(format!("CNKI-DB  {state}")), chunks[0]);
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(chunks[1]);
    let sub_items: Vec<ListItem> = if subs.is_empty() {
        vec![ListItem::new("还没有订阅. 按 a 添加期刊")]
    } else {
        subs.iter()
            .map(|row| {
                let mut text = format!(
                    "{}  {}  {}-{}  {}/{}  失败 {}",
                    row.pykm, row.name, row.year_from, row.year_to, row.done, row.total, row.failed
                );
                if row.scan_failed > 0 {
                    text.push_str("  扫描失败");
                }
                ListItem::new(text)
            })
            .collect()
    };
    let mut sub_state = ListState::default();
    if !subs.is_empty() {
        sub_state.select(Some(selected));
    }
    let sub_list = List::new(sub_items)
        .block(Block::bordered().title("期刊"))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(sub_list, body[0], &mut sub_state);
    let job_items: Vec<ListItem> = if jobs.is_empty() {
        vec![ListItem::new("队列是空的")]
    } else {
        jobs.iter()
            .map(|job| {
                let title = clip(&job.title, 28);
                let error = if job.status == "failed" && !job.last_error.is_empty() {
                    format!("  {}", clip(&job.last_error, 24))
                } else {
                    String::new()
                };
                ListItem::new(format!(
                    "{} {}  {} {}  {title}{error}",
                    status_label(&job.status),
                    job.stage,
                    job.pykm,
                    job.year
                ))
            })
            .collect()
    };
    let jobs_list = List::new(job_items).block(Block::bordered().title("队列"));
    frame.render_widget(jobs_list, body[1]);
    frame.render_widget(
        Line::from("a 添加   d 删除   s 开始或暂停   f 重试失败   方向键选择   q 退出"),
        chunks[2],
    );
    let tail: Vec<Line> = logs.iter().rev().take(7).rev().cloned().map(Line::from).collect();
    frame.render_widget(
        Paragraph::new(tail)
            .block(Block::bordered().title("日志"))
            .wrap(Wrap { trim: false }),
        chunks[3],
    );
    if form.active {
        let width = 62.min(area.width.saturating_sub(2));
        let height = 9.min(area.height.saturating_sub(2));
        let popup = Rect::new(
            area.x + (area.width.saturating_sub(width)) / 2,
            area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        );
        let fields = [
            format!("期刊代码  {}", form.pykm),
            format!("期刊名    {}", form.name),
            format!("起始年    {}", form.year_from),
            format!("结束年    {}", form.year_to),
        ];
        let lines: Vec<Line> = fields
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                let mark = if index == form.field { "> " } else { "  " };
                Line::from(format!("{mark}{text}"))
            })
            .chain(std::iter::once(Line::from("Tab 切换   Enter 确认   Esc 取消")))
            .collect();
        frame.render_widget(Paragraph::new(lines).block(Block::bordered().title("添加期刊")), popup);
    }
}

fn current_field(form: &mut Form) -> &mut String {
    match form.field {
        0 => &mut form.pykm,
        1 => &mut form.name,
        2 => &mut form.year_from,
        _ => &mut form.year_to,
    }
}

fn push_field(form: &mut Form, ch: char) {
    let field = form.field;
    let text = current_field(form);
    match field {
        0 if text.chars().count() < 32 && (ch.is_ascii_alphanumeric() || ch == '_') => text.push(ch),
        1 if text.chars().count() < 80 && !ch.is_control() => text.push(ch),
        2 | 3 if text.chars().count() < 4 && ch.is_ascii_digit() => text.push(ch),
        _ => {}
    }
}

fn parse_year(text: &str) -> i32 {
    text.trim().parse().unwrap_or(0)
}

fn status_label(status: &str) -> &'static str {
    match status {
        "running" => "进行",
        "failed" => "失败",
        "pending" => "等待",
        "skipped" => "跳过",
        "done" => "完成",
        _ => "其他",
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
