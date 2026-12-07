use std::time::Duration;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::gpui_component::scroll::ScrollableElement;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, TitleBar,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use smol::Timer;

use crate::config;
use crate::lane::{self, LaneView};
use crate::logbuf;
use crate::store::{self, Db, FailItem, JournalRow, QueueItem, QueueKind, Totals, YearStat};
use crate::worker;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Plan,
    Meta,
    Download,
    Convert,
    Advanced,
}

struct Snap {
    paused: bool,
    totals: Totals,
    journals: Vec<JournalRow>,
    meta: Vec<QueueItem>,
    meta_total: i64,
    pdf: Vec<QueueItem>,
    pdf_total: i64,
    convert: Vec<QueueItem>,
    convert_total: i64,
    failures: Vec<FailItem>,
    lanes: Vec<LaneView>,
    batch: String,
    logs: Vec<String>,
}

pub struct AppView {
    db: Db,
    page: Page,
    selected: Option<String>,
    notice: String,
    url_input: Entity<InputState>,
    year_input: Entity<InputState>,
    token_input: Entity<InputState>,
    pg_input: Entity<InputState>,
    ocr_name_input: Entity<InputState>,
    ocr_url_input: Entity<InputState>,
    snap: Snap,
}

impl AppView {
    fn new(db: Db, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = config::load_and_apply().unwrap_or_default();
        let backend = config.active().unwrap_or_default();
        let url_input = cx.new(|cx| InputState::new(window, cx).placeholder("https://navi.cnki.net/knavi/detail?p=..."));
        let year_input = cx.new(|cx| InputState::new(window, cx).placeholder("2024 或 2018-2024"));
        let token_input = cx.new(|cx| InputState::new(window, cx).placeholder("MinerU Token").masked(true));
        let pg_input = cx.new(|cx| InputState::new(window, cx).placeholder("postgres://cnki:123456@localhost/cnki"));
        let ocr_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("ddddocr"));
        let ocr_url_input = cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:8000"));
        token_input.update(cx, |state, cx| {
            state.set_value(config.mineru_token.clone(), window, cx);
        });
        pg_input.update(cx, |state, cx| {
            state.set_value(config.pg_url.clone(), window, cx);
        });
        ocr_name_input.update(cx, |state, cx| {
            state.set_value(backend.name.clone(), window, cx);
        });
        ocr_url_input.update(cx, |state, cx| {
            state.set_value(backend.url.clone(), window, cx);
        });
        let mut view = Self {
            db,
            page: Page::Home,
            selected: None,
            notice: String::new(),
            url_input,
            year_input,
            token_input,
            pg_input,
            ocr_name_input,
            ocr_url_input,
            snap: empty_snap(),
        };
        view.reload();
        cx.spawn(async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(500)).await;
                if this
                    .update(cx, |this, cx| {
                        this.reload();
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        view
    }

    fn reload(&mut self) {
        let db = &self.db;
        self.snap.paused = store::is_paused(db).unwrap_or(true);
        self.snap.totals = store::totals(db).unwrap_or_else(|_| empty_totals());
        self.snap.journals = store::journals(db).unwrap_or_default();
        if let Some(url) = &self.selected {
            if !self.snap.journals.iter().any(|row| &row.navi_url == url) {
                self.selected = None;
            }
        }
        if let Ok((total, items)) = store::queue(db, QueueKind::Meta) {
            self.snap.meta_total = total;
            self.snap.meta = items;
        }
        if let Ok((total, items)) = store::queue(db, QueueKind::Pdf) {
            self.snap.pdf_total = total;
            self.snap.pdf = items;
        }
        if let Ok((total, items)) = store::queue(db, QueueKind::Mineru) {
            self.snap.convert_total = total;
            self.snap.convert = items;
        }
        self.snap.failures = store::recent_failures(db, 8).unwrap_or_default();
        self.snap.lanes = lane::snapshot();
        self.snap.batch = lane::batch();
        self.snap.logs = logbuf::snapshot();
    }

    fn menu(&self, cx: &mut Context<Self>) -> SidebarMenu {
        let entity = cx.entity();
        SidebarMenu::new().children([
            item(Page::Home, self.page, entity.clone(), "主页", IconName::LayoutDashboard),
            item(Page::Plan, self.page, entity.clone(), "规划", IconName::Folder),
            item(Page::Meta, self.page, entity.clone(), "元数据", IconName::Inbox),
            item(Page::Download, self.page, entity.clone(), "下载", IconName::HardDrive),
            item(Page::Convert, self.page, entity.clone(), "转换", IconName::Cpu),
            item(Page::Advanced, self.page, entity, "高级", IconName::Settings),
        ])
    }

    fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Home => self.home(cx),
            Page::Plan => self.plan(window, cx),
            Page::Meta => {
                let lanes = self.snap.lanes.clone();
                let items = self.snap.meta.clone();
                let total = self.snap.meta_total;
                Self::queue_page("题录 8 路", &lanes, "题录", total, &items, cx)
            }
            Page::Download => {
                let lanes = self.snap.lanes.clone();
                let items = self.snap.pdf.clone();
                let total = self.snap.pdf_total;
                Self::queue_page("下载 16 路", &lanes, "下载", total, &items, cx)
            }
            Page::Convert => self.convert_page(cx),
            Page::Advanced => self.advanced(cx),
        }
    }

    fn home(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let totals = &self.snap.totals;
        let pct = if totals.papers <= 0 {
            0.0
        } else {
            (totals.stored as f32) * 100.0 / (totals.papers as f32)
        };
        let paused = self.snap.paused;
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(stat("目录", totals.papers, cx))
                    .child(stat("题录", totals.waiting_meta, cx))
                    .child(stat("PDF", totals.waiting_pdf, cx))
                    .child(stat("转换", totals.waiting_mineru, cx))
                    .child(stat("入库", totals.stored, cx))
                    .child(stat("失败", totals.failed, cx)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(Progress::new("home-progress").value(pct))
                    .child(format!("入库 {} / {}", totals.stored, totals.papers)),
            )
            .child(
                h_flex().gap_2().child(
                    Button::new("pause")
                        .label(if paused { "开始同步" } else { "暂停" })
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let next = !this.snap.paused;
                            if store::set_paused(&this.db, next).is_ok() {
                                logbuf::line(if next { "同步已暂停" } else { "开始同步" });
                                this.reload();
                            }
                            cx.notify();
                        })),
                ).child(
                    Button::new("retry-home")
                        .label("重试失败")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if store::clear_errors(&this.db).is_ok() {
                                logbuf::line("失败任务已重新排队");
                                this.notice = "失败任务已重新排队".to_string();
                                this.reload();
                            }
                            cx.notify();
                        })),
                ),
            )
            .child(section_title("最近失败"))
            .children(failure_lines(&self.snap.failures))
            .child(section_title("日志"))
            .children(log_lines(&self.snap.logs))
            .into_any_element()
    }

    fn plan(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.selected.clone();
        let journals = self.snap.journals.clone();
        let entity = cx.entity();
        v_flex()
            .gap_3()
            .child(section_title("添加期刊"))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.url_input)))
                    .child(
                        Button::new("add-journal")
                            .label("添加")
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let url = this.url_input.read(cx).value().to_string();
                                match store::add_journal(&this.db, url.trim()) {
                                    Ok(added) => {
                                        this.notice = if added.restored {
                                            let label = if added.name.is_empty() {
                                                "这个期刊".to_string()
                                            } else {
                                                added.name
                                            };
                                            format!("已恢复 {label}, 已有目录会按增量继续")
                                        } else {
                                            "已添加期刊".to_string()
                                        };
                                        logbuf::line(this.notice.clone());
                                        this.reload();
                                    }
                                    Err(err) => this.notice = err.to_string(),
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(section_title("扫描年份"))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(220.)).child(Input::new(&self.year_input)))
                    .child(
                        Button::new("scan-years")
                            .label("扫描")
                            .primary()
                            .disabled(selected.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(url) = this.selected.clone() else {
                                    this.notice = "先在下面选中一本期刊".to_string();
                                    cx.notify();
                                    return;
                                };
                                let text = this.year_input.read(cx).value().to_string();
                                let Some((from_year, to_year)) = parse_years(text.trim()) else {
                                    this.notice = "年份写成 2024 或 2018-2024".to_string();
                                    cx.notify();
                                    return;
                                };
                                worker::request_scan(url, (from_year, to_year));
                                let span = if from_year == to_year {
                                    format!("{from_year}")
                                } else {
                                    format!("{from_year}-{to_year}")
                                };
                                this.notice = format!("已安排扫描 {span}. 已有目录的年份只补新论文");
                                logbuf::line(this.notice.clone());
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("remove-journal")
                            .label("移出列表")
                            .disabled(selected.is_none())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(url) = this.selected.clone() else {
                                    return;
                                };
                                if store::delete_journal(&this.db, &url).is_ok() {
                                    this.notice = "已移出列表, 目录仍保留, 再添加会按已有年份增量".to_string();
                                    logbuf::line(this.notice.clone());
                                    this.selected = None;
                                    this.reload();
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()))
            .child(section_title("同步情况"))
            .children(journal_cards(journals, selected.as_deref(), entity, cx))
            .into_any_element()
    }

    fn queue_page(
        title: &str,
        lanes: &[LaneView],
        pool: &str,
        total: i64,
        items: &[QueueItem],
        cx: &App,
    ) -> AnyElement {
        let mine: Vec<&LaneView> = lanes.iter().filter(|lane| lane.pool == pool).collect();
        v_flex()
            .gap_3()
            .child(section_title(title))
            .children(mine.iter().copied().map(lane_line))
            .child(section_title(&format!("队列 {total}")))
            .children(if items.is_empty() {
                vec![div().text_sm().child("这一步没有等待中的论文").into_any_element()]
            } else {
                items.iter().map(|item| queue_line(item, cx)).collect()
            })
            .into_any_element()
    }

    fn convert_page(&self, cx: &App) -> AnyElement {
        let batch = if self.snap.batch.is_empty() {
            "MinerU 空闲, 凑满 50 篇后上传".to_string()
        } else {
            self.snap.batch.clone()
        };
        v_flex()
            .gap_3()
            .child(section_title("转换"))
            .child(batch)
            .child("下载完成的 PDF 会先凑成 50 篇, 再一次交给 MinerU. 队列里不够 50 篇, 并且没有正在下载的任务时, 会把现有的一起上传.")
            .child(section_title(&format!("队列 {}", self.snap.convert_total)))
            .children(if self.snap.convert.is_empty() {
                vec![div().text_sm().child("没有等待转换的论文").into_any_element()]
            } else {
                self.snap.convert.iter().map(|item| queue_line(item, cx)).collect()
            })
            .into_any_element()
    }

    fn advanced(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .w_full()
            .max_w(px(640.))
            .child(section_title("凭据"))
            .child("MinerU Token")
            .child(Input::new(&self.token_input).mask_toggle())
            .child("PostgreSQL")
            .child(Input::new(&self.pg_input))
            .child(section_title("识别"))
            .child("后端名称")
            .child(Input::new(&self.ocr_name_input))
            .child("服务地址")
            .child(Input::new(&self.ocr_url_input))
            .child("协议是 ddddocr 的 HTTP 接口: /ocr, /det, /status. 多个后端写在 ocr_backends, 这里改的是当前使用的那一个.")
            .child(
                Button::new("save-config")
                    .label("保存")
                    .primary()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let mut config = config::load_and_apply().unwrap_or_default();
                        config.mineru_token = this.token_input.read(cx).value().to_string();
                        config.pg_url = this.pg_input.read(cx).value().to_string();
                        let name = this.ocr_name_input.read(cx).value().to_string();
                        let url = this.ocr_url_input.read(cx).value().to_string();
                        let saved = match config.set_active(&name, &url) {
                            Ok(()) => config::write(&config),
                            Err(err) => Err(err),
                        };
                        match saved {
                            Ok(()) => {
                                config::apply(&config);
                                this.notice = format!("已写入 {}", config::path().display());
                                logbuf::line(format!("已保存 config.json, 识别后端 {name}"));
                            }
                            Err(err) => this.notice = err.to_string(),
                        }
                        let _ = window;
                        cx.notify();
                    })),
            )
            .child(format!("文件 {}", config::path().display()))
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()))
            .child("程序启动时读取运行目录里的 config.json. Token 在下一次转换时使用, 数据库地址在下次连接时使用, 点选验证每次都读当前识别后端.")
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let paused = if self.snap.paused { "已暂停" } else { "进行中" };
        v_flex().size_full().bg(cx.theme().background).child(
            TitleBar::new().child(
                h_flex()
                    .w_full()
                    .pr_2()
                    .items_center()
                    .gap_3()
                    .child("CNKI-DB")
                    .child(paused),
            ),
        ).child(
            h_flex().flex_1().min_h_0().overflow_hidden().child(
                Sidebar::new("nav")
                    .w(px(196.))
                    .header(SidebarHeader::new().child("期刊镜像"))
                    .child(SidebarGroup::new("菜单").child(self.menu(cx)))
                    .footer(SidebarFooter::new().child("8 路题录  16 路下载")),
            ).child(
                div()
                    .id(page_id(self.page))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scrollbar()
                    .p_4()
                    .child(self.page(window, cx)),
            ),
        )
    }
}

pub fn run(db: Db) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(760.)), cx)),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let db = db.clone();
                cx.new(|cx| AppView::new(db, window, cx))
            })
            .detach_and_log_err(cx);
        });
}

fn item(
    page: Page,
    current: Page,
    entity: Entity<AppView>,
    label: &'static str,
    icon: IconName,
) -> SidebarMenuItem {
    SidebarMenuItem::new(label)
        .icon(icon)
        .active(page == current)
        .on_click(move |_, _, cx| {
            entity.update(cx, |this, cx| {
                this.page = page;
                this.notice.clear();
                cx.notify();
            });
        })
}

fn page_id(page: Page) -> &'static str {
    match page {
        Page::Home => "page-home",
        Page::Plan => "page-plan",
        Page::Meta => "page-meta",
        Page::Download => "page-download",
        Page::Convert => "page-convert",
        Page::Advanced => "page-advanced",
    }
}

fn stat(label: &'static str, value: i64, cx: &App) -> AnyElement {
    v_flex()
        .w(px(148.))
        .p_3()
        .gap_1()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().border)
        .child(div().text_sm().child(label))
        .child(div().text_lg().child(value.to_string()))
        .into_any_element()
}

fn section_title(text: &str) -> AnyElement {
    div()
        .font_weight(FontWeight::BOLD)
        .child(text.to_string())
        .into_any_element()
}

fn journal_cards(
    journals: Vec<JournalRow>,
    selected: Option<&str>,
    entity: Entity<AppView>,
    cx: &App,
) -> Vec<AnyElement> {
    let mut cards = Vec::new();
    for (index, row) in journals.into_iter().enumerate() {
        let on = selected == Some(row.navi_url.as_str());
        cards.push(journal_card(index, row, on, entity.clone(), cx));
    }
    cards
}

fn journal_card(
    index: usize,
    row: JournalRow,
    selected: bool,
    entity: Entity<AppView>,
    cx: &App,
) -> AnyElement {
    let url = row.navi_url.clone();
    let name = if row.name.is_empty() {
        clip(&row.navi_url, 42)
    } else {
        row.name.clone()
    };
    let code = if row.pykm.is_empty() {
        "待扫描".to_string()
    } else {
        row.pykm.clone()
    };
    let synced = row.years.iter().filter(|year| year_done(year)).count();
    let border = if selected { cx.theme().sidebar_primary } else { cx.theme().border };
    v_flex()
        .id(SharedString::from(format!("journal-{index}")))
        .gap_2()
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(border)
        .on_click(move |_, _, cx| {
            entity.update(cx, |this, cx| {
                this.selected = Some(url.clone());
                cx.notify();
            });
        })
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().font_weight(FontWeight::BOLD).child(name))
                .child(code)
                .child(format!("已同步 {synced}/{} 年", row.years.len()))
                .child(format!("{}/{}", row.stored, row.total))
                .when(row.failed > 0, |this| this.child(format!("失败 {}", row.failed))),
        )
        .child(if row.years.is_empty() {
            "还没有目录, 选中后填写年份再扫描".to_string()
        } else {
            row.years
                .iter()
                .map(year_text)
                .collect::<Vec<_>>()
                .join("    ")
        })
        .into_any_element()
}

fn year_done(year: &YearStat) -> bool {
    year.papers > 0 && year.stored + year.nopdf == year.papers && year.stored > 0
}

fn year_text(year: &YearStat) -> String {
    if year.papers > 0 && year.stored == year.papers {
        format!("{} 已同步", year.year)
    } else if year.papers > 0 && year.nopdf == year.papers {
        format!("{} 无PDF", year.year)
    } else if year.catalog == year.papers {
        format!("{} 未同步 {}", year.year, year.papers)
    } else {
        format!("{} {}/{}", year.year, year.stored, year.papers)
    }
}

fn lane_line(lane: &LaneView) -> AnyElement {
    let work = if lane.paper.is_empty() {
        lane.phase.clone()
    } else {
        format!("{}  {}  {}", lane.phase, lane.paper, clip(&lane.title, 24))
    };
    let school = if lane.school.is_empty() {
        "未登录".to_string()
    } else {
        clip(&lane.school, 12)
    };
    div()
        .text_sm()
        .child(format!(
            "{:>2}  {:<10}  {}  {}",
            lane.index, lane.finger, school, work
        ))
        .into_any_element()
}

fn queue_line(item: &QueueItem, _: &App) -> AnyElement {
    let mark = if item.busy { "进行中" } else { item.sync.as_str() };
    let error = if item.error.is_empty() {
        String::new()
    } else {
        format!("  {}", clip(&item.error, 40))
    };
    div()
        .text_sm()
        .child(format!(
            "{}-{}  {}  {}  {}{error}",
            item.year,
            item.issue,
            clip(&item.title, 28),
            item.sync,
            mark
        ))
        .into_any_element()
}

fn failure_lines(items: &[FailItem]) -> Vec<AnyElement> {
    if items.is_empty() {
        return vec![div().text_sm().child("没有失败").into_any_element()];
    }
    items
        .iter()
        .map(|item| {
            div()
                .text_sm()
                .child(format!(
                    "{}  {}  {}",
                    item.paper_id,
                    clip(&item.title, 20),
                    clip(&item.error, 36)
                ))
                .into_any_element()
        })
        .collect()
}

fn log_lines(logs: &[String]) -> Vec<AnyElement> {
    let lines: Vec<&String> = logs.iter().rev().take(8).collect();
    if lines.is_empty() {
        return vec![div().text_sm().child("日志写在运行目录的 info.log").into_any_element()];
    }
    lines
        .into_iter()
        .rev()
        .map(|line| div().text_sm().child(line.clone()).into_any_element())
        .collect()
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

fn clip(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn empty_totals() -> Totals {
    Totals {
        papers: 0,
        waiting_meta: 0,
        waiting_pdf: 0,
        waiting_mineru: 0,
        stored: 0,
        failed: 0,
    }
}

fn empty_snap() -> Snap {
    Snap {
        paused: true,
        totals: empty_totals(),
        journals: Vec::new(),
        meta: Vec::new(),
        meta_total: 0,
        pdf: Vec::new(),
        pdf_total: 0,
        convert: Vec::new(),
        convert_total: 0,
        failures: Vec::new(),
        lanes: Vec::new(),
        batch: String::new(),
        logs: Vec::new(),
    }
}
