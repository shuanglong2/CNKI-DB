use std::time::Duration;

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::theme::{Theme, ThemeMode};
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
use crate::metrics::{self, Meter};
use crate::store::{self, Db, JournalRow, QueueItem, QueueKind, Totals, YearStat};
use crate::worker;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Plan,
    Meta,
    Pdf,
    Convert,
    Index,
    Settings,
}

struct Snap {
    pause_meta: bool,
    pause_pdf: bool,
    pause_convert: bool,
    pause_index: bool,
    totals: Totals,
    journals: Vec<JournalRow>,
    meta: Vec<QueueItem>,
    meta_total: i64,
    pdf: Vec<QueueItem>,
    pdf_total: i64,
    convert: Vec<QueueItem>,
    convert_total: i64,
    index: Vec<QueueItem>,
    index_total: i64,
    embed_ready: bool,
    lanes: Vec<LaneView>,
    batch: String,
    meter: Meter,
}

pub struct AppView {
    db: Db,
    page: Page,
    selected: Option<String>,
    picked: Vec<i32>,
    notice: String,
    url_input: Entity<InputState>,
    year_input: Entity<InputState>,
    token_input: Entity<InputState>,
    pg_input: Entity<InputState>,
    ocr_name_input: Entity<InputState>,
    ocr_url_input: Entity<InputState>,
    data_input: Entity<InputState>,
    embed_input: Entity<InputState>,
    rerank_input: Entity<InputState>,
    query_input: Entity<InputState>,
    filter_pykm: Entity<InputState>,
    filter_year: Entity<InputState>,
    hits: Vec<String>,
    snap: Snap,
}

impl AppView {
    fn new(db: Db, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = config::load().unwrap_or_default();
        let backend = config.active().unwrap_or_default();
        let url_input = cx.new(|cx| InputState::new(window, cx).placeholder("https://navi.cnki.net/knavi/detail?p=..."));
        let year_input = cx.new(|cx| InputState::new(window, cx).placeholder("2024 或 2018-2024"));
        let token_input = cx.new(|cx| InputState::new(window, cx).placeholder("MinerU Token").masked(true));
        let pg_input = cx.new(|cx| InputState::new(window, cx).placeholder("postgres://cnki:123456@localhost/cnki"));
        let ocr_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("ddddocr"));
        let ocr_url_input = cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:8000"));
        let data_input = cx.new(|cx| InputState::new(window, cx).placeholder(r"D:\Data\CNKI\Papers"));
        let embed_input = cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:8080"));
        let rerank_input = cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:8081"));
        let query_input = cx.new(|cx| InputState::new(window, cx).placeholder("检索词"));
        let filter_pykm = cx.new(|cx| InputState::new(window, cx).placeholder("期刊代码, 可空"));
        let filter_year = cx.new(|cx| InputState::new(window, cx).placeholder("年份, 可空"));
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
        data_input.update(cx, |state, cx| {
            state.set_value(config.data_root.clone(), window, cx);
        });
        embed_input.update(cx, |state, cx| {
            state.set_value(config.embed_url.clone(), window, cx);
        });
        rerank_input.update(cx, |state, cx| {
            state.set_value(config.rerank_url.clone(), window, cx);
        });
        let mut view = Self {
            db,
            page: Page::Home,
            selected: None,
            picked: Vec::new(),
            notice: String::new(),
            url_input,
            year_input,
            token_input,
            pg_input,
            ocr_name_input,
            ocr_url_input,
            data_input,
            embed_input,
            rerank_input,
            query_input,
            filter_pykm,
            filter_year,
            hits: Vec::new(),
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
        self.snap.pause_meta = store::stage_paused(db, store::Stage::Meta).unwrap_or(true);
        self.snap.pause_pdf = store::stage_paused(db, store::Stage::Pdf).unwrap_or(true);
        self.snap.pause_convert = store::stage_paused(db, store::Stage::Convert).unwrap_or(true);
        self.snap.pause_index = store::stage_paused(db, store::Stage::Index).unwrap_or(true);
        self.snap.embed_ready = config::load().map(|item| !item.embed_url.trim().is_empty()).unwrap_or(false);
        self.snap.totals = store::totals(db).unwrap_or_else(|_| empty_totals());
        self.snap.journals = store::journals(db).unwrap_or_default();
        if let Some(url) = &self.selected {
            if !self.snap.journals.iter().any(|row| &row.navi_url == url) {
                self.selected = None;
                self.picked.clear();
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
        if let Ok((total, items)) = store::queue(db, QueueKind::Convert) {
            self.snap.convert_total = total;
            self.snap.convert = items;
        }
        if let Ok((total, items)) = store::queue(db, QueueKind::Index) {
            self.snap.index_total = total;
            self.snap.index = items;
        }
        self.snap.lanes = lane::snapshot();
        self.snap.batch = lane::batch();
        self.snap.meter = metrics::sample();
    }

    fn menu(&self, cx: &mut Context<Self>) -> SidebarMenu {
        let entity = cx.entity();
        SidebarMenu::new().children([
            item(Page::Home, self.page, entity.clone(), "主页", IconName::LayoutDashboard),
            item(Page::Plan, self.page, entity.clone(), "规划", IconName::Folder),
            item(Page::Meta, self.page, entity.clone(), "元数据", IconName::Inbox),
            item(Page::Pdf, self.page, entity.clone(), "PDF", IconName::HardDrive),
            item(Page::Convert, self.page, entity.clone(), "转换", IconName::Cpu),
            item(Page::Index, self.page, entity.clone(), "索引", IconName::GalleryVerticalEnd),
            item(Page::Settings, self.page, entity, "设置", IconName::Settings),
        ])
    }

    fn page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Home => self.home(cx),
            Page::Plan => self.plan(window, cx),
            Page::Meta => self.queue_page(store::Stage::Meta, "元数据", "题录", cx),
            Page::Pdf => self.queue_page(store::Stage::Pdf, "PDF", "下载", cx),
            Page::Convert => self.convert_page(cx),
            Page::Index => self.index_page(cx),
            Page::Settings => self.settings(cx),
        }
    }

    fn home(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let totals = self.snap.totals.clone();
        let journals = self.snap.journals.len() as i64;
        let meter = self.snap.meter;
        let pct = if totals.papers <= 0 {
            0.0
        } else {
            (totals.index.done as f32) * 100.0 / (totals.papers as f32)
        };
        v_flex()
            .gap_4()
            .child(section_title("占用"))
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(meter_card("CPU", &format!("{:.1}%", meter.cpu), "本程序, 按全部核心折算", cx))
                    .child(meter_card("内存", &bytes(meter.memory), "本程序工作集", cx))
                    .child(meter_card(
                        "硬盘",
                        &format!("读 {}", rate(meter.disk_read)),
                        &format!("写 {} · 本程序", rate(meter.disk_write)),
                        cx,
                    ))
                    .child(meter_card(
                        "网络",
                        &format!("下行 {}", rate(meter.net_in)),
                        &format!("上行 {} · 本机", rate(meter.net_out)),
                        cx,
                    )),
            )
            .child(section_title("任务"))
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(stat("期刊", journals, cx))
                    .child(stat("论文", totals.papers, cx))
                    .child(stage_stat("元数据", totals.meta, cx))
                    .child(stage_stat("PDF", totals.pdf, cx))
                    .child(stage_stat("转换", totals.convert, cx))
                    .child(stage_stat("索引", totals.index, cx)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(Progress::new("home-progress").value(pct))
                    .child(format!(
                        "索引 {} / {}  ·  PDF 无原文 {}",
                        totals.index.done, totals.papers, totals.pdf_none
                    )),
            )
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()))
            .into_any_element()
    }

    fn plan(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.selected.clone();
        let journals = self.snap.journals.clone();
        let entity = cx.entity();
        let current = journals.iter().find(|row| Some(&row.navi_url) == selected.as_ref()).cloned();
        h_flex()
            .h_full()
            .min_h_0()
            .gap_4()
            .child(self.journal_pane(journals, selected.as_deref(), entity.clone(), cx))
            .child(self.year_pane(current, entity, cx))
            .into_any_element()
    }

    fn journal_pane(
        &self,
        journals: Vec<JournalRow>,
        selected: Option<&str>,
        entity: Entity<AppView>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut list = v_flex().gap_2();
        if journals.is_empty() {
            list = list.child(muted("还没有期刊. 在上面粘贴导航页地址."));
        }
        for (index, row) in journals.into_iter().enumerate() {
            let on = selected == Some(row.navi_url.as_str());
            list = list.child(journal_card(index, row, on, entity.clone(), cx));
        }
        v_flex()
            .w(px(360.))
            .h_full()
            .min_h_0()
            .gap_3()
            .child(section_title("期刊"))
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
                                let url = url.trim().to_string();
                                match store::add_journal(&this.db, &url) {
                                    Ok(_) => {
                                        let _ = store::set_note(&this.db, &url, "正在解析期刊信息");
                                        this.selected = Some(url.clone());
                                        this.picked.clear();
                                        worker::request_preview(url);
                                        this.notice = "正在解析期刊信息".to_string();
                                        logbuf::line(this.notice.clone());
                                        this.reload();
                                    }
                                    Err(err) => this.notice = err.to_string(),
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("plan-journals")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .into_any_element()
    }

    fn year_pane(&self, row: Option<JournalRow>, entity: Entity<AppView>, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = row else {
            return v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .child(muted("在左边点一本期刊, 再为它指定要同步的年份"))
                .into_any_element();
        };
        let name = journal_name(&row);
        let code = if row.pykm.is_empty() { "待解析".to_string() } else { row.pykm.clone() };
        let picked = self.picked.clone();
        let years = row.years.clone();
        let note = row.note.clone();
        let url = row.navi_url.clone();
        let list = if years.is_empty() {
            muted(if note.is_empty() {
                "还没有年份. 解析完成后会出现在这里, 也可以手动添加"
            } else {
                "年份还在解析"
            })
        } else {
            year_list(&url, &years, &picked, entity, cx)
        };
        let pane = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_lg().font_weight(FontWeight::BOLD).child(name))
                            .child(code),
                    )
                    .child(
                        Button::new("remove-journal")
                            .label("移出列表")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(url) = this.selected.clone() else {
                                    return;
                                };
                                if store::delete_journal(&this.db, &url).is_ok() {
                                    this.notice = "已移出列表, 目录仍保留, 再添加会按已有年份增量".to_string();
                                    logbuf::line(this.notice.clone());
                                    this.selected = None;
                                    this.picked.clear();
                                    this.reload();
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(format!("{} 篇, 索引 {}, 失败 {}", row.total, row.stored, row.failed))
            .when(!note.is_empty(), |this| this.child(muted(&note)))
            .child(muted("点一行勾选, 再点取消. 扫描时已有目录的年份只补新论文."))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(220.)).child(Input::new(&self.year_input)))
                    .child(
                        Button::new("pick-years")
                            .label("添加")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let Some(url) = this.selected.clone() else {
                                    this.notice = "先在左边选中一本期刊".to_string();
                                    cx.notify();
                                    return;
                                };
                                let text = this.year_input.read(cx).value().to_string();
                                let Some((from_year, to_year)) = parse_years(text.trim()) else {
                                    this.notice = "年份写成 2024 或 2018-2024".to_string();
                                    cx.notify();
                                    return;
                                };
                                if to_year - from_year > 40 {
                                    this.notice = "一次最多添加 40 年".to_string();
                                    cx.notify();
                                    return;
                                }
                                let years: Vec<i32> = (from_year..=to_year).collect();
                                if let Err(err) = store::remember_years(&this.db, &url, &years) {
                                    this.notice = err.to_string();
                                    cx.notify();
                                    return;
                                }
                                for year in &years {
                                    if !this.picked.contains(year) {
                                        this.picked.push(*year);
                                    }
                                }
                                this.picked.sort_unstable();
                                this.year_input.update(cx, |state, cx| {
                                    state.set_value(String::new(), window, cx);
                                });
                                this.notice = format!("已加入 {} 个年份", years.len());
                                this.reload();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("enqueue-years")
                            .label("扫描")
                            .primary()
                            .disabled(picked.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(url) = this.selected.clone() else {
                                    this.notice = "先在左边选中一本期刊".to_string();
                                    cx.notify();
                                    return;
                                };
                                if this.picked.is_empty() {
                                    this.notice = "先勾选要扫描的年份".to_string();
                                    cx.notify();
                                    return;
                                }
                                let years = this.picked.clone();
                                for year in &years {
                                    worker::request_scan(url.clone(), (*year, *year));
                                }
                                this.notice = format!("开始扫描 {} 个年份, 已有目录的只补新论文", years.len());
                                logbuf::line(this.notice.clone());
                                cx.notify();
                            })),
                    ),
            )
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()));
        pane.child(section_title("年份")).child(list).into_any_element()
    }

    fn queue_page(&mut self, stage: store::Stage, title: &str, pool: &str, cx: &mut Context<Self>) -> AnyElement {
        let lanes = self.snap.lanes.clone();
        let (items, total) = match stage {
            store::Stage::Meta => (self.snap.meta.clone(), self.snap.meta_total),
            store::Stage::Pdf => (self.snap.pdf.clone(), self.snap.pdf_total),
            store::Stage::Convert => (self.snap.convert.clone(), self.snap.convert_total),
            store::Stage::Index => (self.snap.index.clone(), self.snap.index_total),
        };
        let mine: Vec<LaneView> = lanes.into_iter().filter(|lane| lane.pool == pool).collect();
        let busy = mine.iter().filter(|lane| !lane.paper.is_empty()).count();
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(section_title(title))
                    .child(muted(&format!("{busy} 路进行中, 共 {} 路", mine.len()))),
            )
            .child(self.stage_actions(stage, cx))
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .children(mine.iter().map(|lane| lane_card(lane, cx))),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("队列"))
                    .child(muted(&format!("{total} 篇"))),
            )
            .children(job_cards(&items, cx))
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()))
            .into_any_element()
    }

    fn stage_actions(&mut self, stage: store::Stage, cx: &mut Context<Self>) -> AnyElement {
        let paused = match stage {
            store::Stage::Meta => self.snap.pause_meta,
            store::Stage::Pdf => self.snap.pause_pdf,
            store::Stage::Convert => self.snap.pause_convert,
            store::Stage::Index => self.snap.pause_index,
        };
        let key = stage.key();
        h_flex()
            .gap_2()
            .child(
                Button::new(SharedString::from(format!("enqueue-{key}")))
                    .label("加入队列")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match store::enqueue(&this.db, stage, None, &[]) {
                            Ok(count) => {
                                this.notice = format!("已加入 {count} 篇");
                                logbuf::line(format!("{} 加入队列 {count} 篇", stage.label()));
                            }
                            Err(err) => this.notice = err.to_string(),
                        }
                        this.reload();
                        cx.notify();
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("run-{key}")))
                    .label(if paused { "开始" } else { "暂停" })
                    .primary()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let next = !match stage {
                            store::Stage::Meta => this.snap.pause_meta,
                            store::Stage::Pdf => this.snap.pause_pdf,
                            store::Stage::Convert => this.snap.pause_convert,
                            store::Stage::Index => this.snap.pause_index,
                        };
                        if store::set_stage_paused(&this.db, stage, next).is_ok() {
                            logbuf::line(if next {
                                format!("{} 已暂停", stage.label())
                            } else {
                                format!("{} 开始", stage.label())
                            });
                            this.reload();
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("retry-{key}")))
                    .label("重试失败")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if store::retry_stage(&this.db, stage).is_ok() {
                            this.notice = format!("{} 的失败任务已重新排队", stage.label());
                            this.reload();
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn convert_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ready = self.snap.convert_total.min(50);
        let pct = (ready as f32) * 100.0 / 50.0;
        let batch = if self.snap.batch.is_empty() {
            "空闲. 一次最多上传 50 篇已排队的 PDF".to_string()
        } else {
            self.snap.batch.clone()
        };
        v_flex()
            .gap_4()
            .child(section_title("转换"))
            .child(self.stage_actions(store::Stage::Convert, cx))
            .child(
                v_flex()
                    .gap_2()
                    .p_4()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(batch)
                    .child(Progress::new("convert-progress").value(pct))
                    .child(muted(&format!("待转换 {ready}/50"))),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("队列"))
                    .child(muted(&format!("{} 篇", self.snap.convert_total))),
            )
            .children(job_cards(&self.snap.convert, cx))
            .into_any_element()
    }

    fn index_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let items = self.snap.index.clone();
        let total = self.snap.index_total;
        let hits = self.hits.clone();
        let note = if self.snap.embed_ready {
            "嵌入和重排序走 config.json 里的 HTTP 地址, 协议是 TEI 的 /embed 和 /rerank.".to_string()
        } else {
            "config.json 里没有 embed_url, 索引阶段停着. 元数据, PDF 和转换不受影响.".to_string()
        };
        v_flex()
            .gap_4()
            .child(section_title("索引"))
            .child(note)
            .child(self.stage_actions(store::Stage::Index, cx))
            .child(Input::new(&self.query_input))
            .child(Input::new(&self.filter_pykm))
            .child(Input::new(&self.filter_year))
            .child(
                Button::new("search")
                    .label("检索")
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| {
                        let query = this.query_input.read(cx).value().to_string();
                        let pykm = this.filter_pykm.read(cx).value().to_string();
                        let year = this.filter_year.read(cx).value().to_string();
                        this.notice = "正在检索".to_string();
                        cx.notify();
                        cx.spawn(async move |this, cx| {
                            let result = tokio::spawn(crate::rag::ask(query, pykm, year)).await;
                            let _ = this.update(cx, |this, cx| {
                                match result {
                                    Ok(Ok(lines)) => {
                                        this.notice = format!("检索到 {} 段", lines.len());
                                        this.hits = lines;
                                    }
                                    Ok(Err(err)) => {
                                        this.notice = err.to_string();
                                        this.hits.clear();
                                    }
                                    Err(err) => this.notice = format!("检索任务中断: {err}"),
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    })),
            )
            .children(hits.into_iter().enumerate().map(|(index, text)| {
                div()
                    .id(SharedString::from(format!("hit-{index}")))
                    .p_3()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().sidebar)
                    .child(text)
                    .into_any_element()
            }))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("队列"))
                    .child(muted(&format!("{total} 篇"))),
            )
            .children(job_cards(&items, cx))
            .when(!self.notice.is_empty(), |this| this.child(self.notice.clone()))
            .into_any_element()
    }

    fn settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .w_full()
            .max_w(px(640.))
            .child(section_title("凭据"))
            .child("MinerU Token")
            .child(Input::new(&self.token_input).mask_toggle())
            .child("PostgreSQL")
            .child(Input::new(&self.pg_input))
            .child(section_title("数据"))
            .child("论文目录")
            .child(Input::new(&self.data_input))
            .child("嵌入地址")
            .child(Input::new(&self.embed_input))
            .child("重排序地址")
            .child(Input::new(&self.rerank_input))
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
                        let mut config = config::load().unwrap_or_default();
                        config.mineru_token = this.token_input.read(cx).value().to_string();
                        config.pg_url = this.pg_input.read(cx).value().to_string();
                        config.data_root = this.data_input.read(cx).value().to_string();
                        config.embed_url = this.embed_input.read(cx).value().to_string();
                        config.rerank_url = this.rerank_input.read(cx).value().to_string();
                        let name = this.ocr_name_input.read(cx).value().to_string();
                        let url = this.ocr_url_input.read(cx).value().to_string();
                        let saved = match config.set_active(&name, &url) {
                            Ok(()) => config::write(&config),
                            Err(err) => Err(err),
                        };
                        match saved {
                            Ok(()) => {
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
            .child("程序直接读取运行目录里的 config.json. Token 在下一次转换时使用, 数据库地址在下次连接时使用, 点选验证每次都读当前识别后端.")
            .into_any_element()
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let paused = format!(
            "元数据 {}  PDF {}  转换 {}  索引 {}",
            if self.snap.pause_meta { "停" } else { "跑" },
            if self.snap.pause_pdf { "停" } else { "跑" },
            if self.snap.pause_convert { "停" } else { "跑" },
            if self.snap.pause_index { "停" } else { "跑" },
        );
        v_flex().size_full().bg(cx.theme().background).text_color(cx.theme().foreground).child(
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
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        Theme::update(cx, apply_dracula);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1280.), px(820.)), cx)),
            ..TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let db = db.clone();
            cx.new(|cx| AppView::new(db, window, cx))
        })
        .detach_and_log_err(cx);
    });
}

fn apply_dracula(theme: &mut Theme) {
    let bg = rgb(0x282a36).into();
    let panel = rgb(0x21222c).into();
    let line = rgb(0x44475a).into();
    let fg = rgb(0xf8f8f2).into();
    let comment = rgb(0x6272a4).into();
    let cyan = rgb(0x8be9fd).into();
    let green = rgb(0x50fa7b).into();
    let orange = rgb(0xffb86c).into();
    let pink = rgb(0xff79c6).into();
    let purple = rgb(0xbd93f9).into();
    let red = rgb(0xff5555).into();
    let yellow = rgb(0xf1fa8c).into();
    let c = &mut theme.colors;
    c.background = bg;
    c.foreground = fg;
    c.border = line;
    c.muted = line;
    c.muted_foreground = comment;
    c.accent = line;
    c.accent_foreground = fg;
    c.primary = purple;
    c.primary_hover = pink;
    c.primary_active = pink;
    c.primary_foreground = bg;
    c.secondary = line;
    c.secondary_hover = comment;
    c.secondary_active = comment;
    c.secondary_foreground = fg;
    c.button = line;
    c.button_hover = comment;
    c.button_active = comment;
    c.button_foreground = fg;
    c.button_primary = purple;
    c.button_primary_hover = pink;
    c.button_primary_active = pink;
    c.button_primary_foreground = bg;
    c.sidebar = panel;
    c.sidebar_foreground = fg;
    c.sidebar_border = line;
    c.sidebar_accent = line;
    c.sidebar_accent_foreground = fg;
    c.sidebar_primary = purple;
    c.sidebar_primary_foreground = bg;
    c.title_bar = panel;
    c.title_bar_border = line;
    c.input = line;
    c.caret = fg;
    c.selection = line;
    c.ring = purple;
    c.list = bg;
    c.list_hover = line;
    c.list_active = line;
    c.popover = panel;
    c.popover_foreground = fg;
    c.danger = red;
    c.danger_hover = red;
    c.danger_active = red;
    c.danger_foreground = bg;
    c.success = green;
    c.success_hover = green;
    c.success_active = green;
    c.success_foreground = bg;
    c.warning = orange;
    c.warning_hover = orange;
    c.warning_active = orange;
    c.warning_foreground = bg;
    c.info = cyan;
    c.info_hover = cyan;
    c.info_active = cyan;
    c.info_foreground = bg;
    c.link = cyan;
    c.link_hover = pink;
    c.link_active = pink;
    c.progress_bar = purple;
    c.scrollbar = panel;
    c.scrollbar_thumb = line;
    c.scrollbar_thumb_hover = comment;
    c.green = green;
    c.yellow = yellow;
    c.cyan = cyan;
    c.red = red;
    c.magenta = purple;
    theme.radius = px(8.);
}

fn item(page: Page, current: Page, entity: Entity<AppView>, label: &'static str, icon: IconName) -> SidebarMenuItem {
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
        Page::Pdf => "page-pdf",
        Page::Convert => "page-convert",
        Page::Index => "page-index",
        Page::Settings => "page-settings",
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
        .bg(cx.theme().sidebar)
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(div().text_lg().child(value.to_string()))
        .into_any_element()
}

fn meter_card(label: &str, value: &str, detail: &str, cx: &App) -> AnyElement {
    v_flex()
        .w(px(220.))
        .p_3()
        .gap_1()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().magenta)
        .bg(cx.theme().sidebar)
        .child(div().text_sm().text_color(cx.theme().cyan).child(label.to_string()))
        .child(div().text_lg().child(value.to_string()))
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(detail.to_string()))
        .into_any_element()
}

fn section_title(text: &str) -> AnyElement {
    div().font_weight(FontWeight::BOLD).child(text.to_string()).into_any_element()
}

fn muted(text: &str) -> AnyElement {
    div().text_sm().text_color(rgb(0x6272a4)).child(text.to_string()).into_any_element()
}

fn journal_name(row: &JournalRow) -> String {
    if row.name.is_empty() {
        clip(&row.navi_url, 28)
    } else {
        row.name.clone()
    }
}

fn journal_card(index: usize, row: JournalRow, selected: bool, entity: Entity<AppView>, cx: &App) -> AnyElement {
    let url = row.navi_url.clone();
    let name = journal_name(&row);
    let code = if row.pykm.is_empty() {
        if row.note.is_empty() { "待解析".to_string() } else { "解析中".to_string() }
    } else {
        row.pykm.clone()
    };
    let synced = row.years.iter().filter(|year| year_done(year)).count();
    let border = if selected { cx.theme().magenta } else { cx.theme().border };
    v_flex()
        .id(SharedString::from(format!("journal-{index}")))
        .gap_1()
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(border)
        .bg(if selected { cx.theme().accent } else { cx.theme().sidebar })
        .on_click(move |_, _, cx| {
            entity.update(cx, |this, cx| {
                if this.selected.as_deref() != Some(url.as_str()) {
                    this.picked.clear();
                    this.notice.clear();
                }
                this.selected = Some(url.clone());
                cx.notify();
            });
        })
        .child(div().font_weight(FontWeight::BOLD).child(name))
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{code}  ·  {synced}/{} 年已索引  ·  {}/{} 篇", row.years.len(), row.stored, row.total)),
        )
        .into_any_element()
}

fn year_list(url: &str, years: &[YearStat], picked: &[i32], entity: Entity<AppView>, cx: &App) -> AnyElement {
    let mut list = v_flex().gap_1();
    for year in years {
        list = list.child(year_row(url, year, picked.contains(&year.year), entity.clone(), cx));
    }
    list.into_any_element()
}

fn year_row(url: &str, year: &YearStat, on: bool, entity: Entity<AppView>, cx: &App) -> AnyElement {
    let year_no = year.year;
    let mark = if on { "✓" } else { "○" };
    let mark_color = if on { cx.theme().green } else { cx.theme().muted_foreground };
    let border = if on { cx.theme().magenta } else { cx.theme().border };
    h_flex()
        .id(year_id(url, year_no))
        .w_full()
        .items_center()
        .gap_3()
        .p_2()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(border)
        .bg(if on { cx.theme().accent } else { cx.theme().sidebar })
        .on_click(move |_, _, cx| {
            entity.update(cx, |this, cx| {
                if let Some(index) = this.picked.iter().position(|item| *item == year_no) {
                    this.picked.remove(index);
                } else {
                    this.picked.push(year_no);
                    this.picked.sort_unstable();
                }
                cx.notify();
            });
        })
        .child(div().text_color(mark_color).child(mark))
        .child(div().w(px(72.)).font_weight(FontWeight::BOLD).child(year_no.to_string()))
        .child(div().flex_1().text_sm().text_color(year_tone(year, cx)).child(year_status(year)))
        .into_any_element()
}

fn year_id(url: &str, year: i32) -> SharedString {
    let hash = url.bytes().fold(0u32, |acc, byte| acc.wrapping_mul(31).wrapping_add(byte as u32));
    SharedString::from(format!("yr-{hash}-{year}"))
}

fn year_done(year: &YearStat) -> bool {
    year.papers > 0 && year.index_done == year.papers
}

fn year_tone(year: &YearStat, cx: &App) -> Hsla {
    if year_done(year) {
        cx.theme().green
    } else if year.meta_done > 0 || year.pdf_done > 0 || year.convert_done > 0 || year.index_done > 0 {
        cx.theme().yellow
    } else if year.papers > 0 {
        cx.theme().cyan
    } else {
        cx.theme().muted_foreground
    }
}

fn year_status(year: &YearStat) -> String {
    if year.papers == 0 {
        "未扫描".to_string()
    } else {
        format!(
            "元数据 {}/{} · PDF {} · 转换 {} · 索引 {}",
            year.meta_done, year.papers, year.pdf_done, year.convert_done, year.index_done
        )
    }
}

fn lane_card(lane: &LaneView, cx: &App) -> AnyElement {
    let working = !lane.paper.is_empty();
    let border = if working { cx.theme().magenta } else { cx.theme().border };
    let phase_color = if working { cx.theme().green } else { cx.theme().muted_foreground };
    let school = if lane.school.is_empty() { "未登录".to_string() } else { clip(&lane.school, 16) };
    let title = if lane.title.is_empty() { "空闲".to_string() } else { clip(&lane.title, 22) };
    v_flex()
        .w(px(228.))
        .gap_1()
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(border)
        .bg(cx.theme().sidebar)
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(div().font_weight(FontWeight::BOLD).child(format!("{} {}", lane.pool, lane.index)))
                .child(div().text_sm().text_color(cx.theme().cyan).child(lane.finger.clone())),
        )
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(school))
        .child(div().text_sm().text_color(phase_color).child(lane.phase.clone()))
        .child(div().text_sm().child(if working { format!("{}  {title}", lane.paper) } else { title }))
        .into_any_element()
}

fn job_cards(items: &[QueueItem], cx: &App) -> Vec<AnyElement> {
    if items.is_empty() {
        return vec![muted("这一步没有等待中的论文")];
    }
    items.iter().map(|item| job_card(item, cx)).collect()
}

fn job_card(item: &QueueItem, cx: &App) -> AnyElement {
    let mark = if item.busy { "进行中" } else if item.error.is_empty() { "等待" } else { "失败" };
    let tone = if item.busy {
        cx.theme().green
    } else if item.error.is_empty() {
        cx.theme().cyan
    } else {
        cx.theme().red
    };
    v_flex()
        .gap_1()
        .p_3()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(if item.busy { cx.theme().magenta } else { cx.theme().border })
        .bg(cx.theme().sidebar)
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_3()
                .child(div().flex_1().min_w_0().child(if item.title.is_empty() {
                    "未命名".to_string()
                } else {
                    clip(&item.title, 42)
                }))
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().background)
                        .text_sm()
                        .text_color(tone)
                        .child(mark.to_string()),
                ),
        )
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!("{} 年 {} 期  ·  {}", item.year, item.issue, item.state)),
        )
        .when(!item.error.is_empty(), |this| {
            this.child(div().text_sm().text_color(cx.theme().red).child(clip(&item.error, 80)))
        })
        .into_any_element()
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

fn bytes(value: u64) -> String {
    let mb = value as f64 / 1024.0 / 1024.0;
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else if mb >= 10.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{mb:.1} MB")
    }
}

fn rate(value: f64) -> String {
    if value < 1024.0 {
        format!("{value:.0} B/s")
    } else if value < 1024.0 * 1024.0 {
        format!("{:.1} KB/s", value / 1024.0)
    } else {
        format!("{:.1} MB/s", value / 1024.0 / 1024.0)
    }
}

fn empty_totals() -> Totals {
    Totals {
        papers: 0,
        meta: store::StageTotals::default(),
        pdf: store::StageTotals::default(),
        convert: store::StageTotals::default(),
        index: store::StageTotals::default(),
        pdf_none: 0,
    }
}

fn stage_stat(label: &'static str, stage: store::StageTotals, cx: &App) -> AnyElement {
    stat_text(label, &format!("排 {}  完 {}  败 {}", stage.queued, stage.done, stage.failed), cx)
}

fn stat_text(label: &'static str, value: &str, cx: &App) -> AnyElement {
    v_flex()
        .w(px(168.))
        .p_3()
        .gap_1()
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().sidebar)
        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(div().text_sm().child(value.to_string()))
        .into_any_element()
}

fn empty_snap() -> Snap {
    Snap {
        pause_meta: true,
        pause_pdf: true,
        pause_convert: true,
        pause_index: true,
        totals: empty_totals(),
        journals: Vec::new(),
        meta: Vec::new(),
        meta_total: 0,
        pdf: Vec::new(),
        pdf_total: 0,
        convert: Vec::new(),
        convert_total: 0,
        index: Vec::new(),
        index_total: 0,
        embed_ready: false,
        lanes: Vec::new(),
        batch: String::new(),
        meter: Meter {
            cpu: 0.0,
            memory: 0,
            disk_read: 0.0,
            disk_write: 0.0,
            net_in: 0.0,
            net_out: 0.0,
        },
    }
}
