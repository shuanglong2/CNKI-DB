use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::error::{Error, Result};
use crate::paths;

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static FILE: Mutex<Option<File>> = Mutex::new(None);
static ANSI: AtomicBool = AtomicBool::new(false);
static CONSOLE: AtomicBool = AtomicBool::new(false);

pub fn open() -> Result<()> {
    prepare_console();
    let path = paths::runtime_dir().join("info.log");
    let file = File::create(&path).map_err(|err| {
        Error::msg(format!("无法写入 {}: {err}", path.display()))
    })?;
    *FILE.lock().unwrap_or_else(|err| err.into_inner()) = Some(file);
    banner(&path);
    line(format!("开始记录 {}", path.display()));
    Ok(())
}

pub fn line(msg: impl Into<String>) {
    let mut text = msg.into().replace(['\r', '\n'], " ");
    let shown = if text.chars().count() > 240 {
        text.chars().take(240).collect()
    } else {
        text.clone()
    };
    if text.chars().count() > 4000 {
        text = text.chars().take(4000).collect();
    }
    let mut guard = LOG.lock().unwrap_or_else(|err| err.into_inner());
    if guard.len() >= 200 {
        guard.pop_front();
    }
    guard.push_back(shown.clone());
    drop(guard);
    let tag = match crate::lane::current() {
        Some(id) => format!("{} ", crate::lane::tag(id)),
        None => String::new(),
    };
    let clock = stamp();
    let mut file = FILE.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(handle) = file.as_mut() {
        let _ = writeln!(handle, "{clock} {tag}{text}");
        let _ = handle.flush();
    }
    drop(file);
    write_console(&clock, tag.trim(), &shown);
}

pub fn snapshot() -> Vec<String> {
    LOG.lock()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .cloned()
        .collect()
}

fn banner(path: &std::path::Path) {
    let title = paint("CNKI-DB", "\x1b[1;38;2;189;147;249m");
    let sub = paint("本地期刊镜像", "\x1b[38;2;98;114;164m");
    let rule = paint("────────────────────────────────", "\x1b[38;2;68;71;90m");
    let file = paint(&path.display().to_string(), "\x1b[38;2;98;114;164m");
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "  {title}  {sub}");
    let _ = writeln!(out, "  {file}");
    let _ = writeln!(out, "  {rule}");
    let _ = out.flush();
}

fn write_console(clock: &str, tag: &str, text: &str) {
    if !CONSOLE.load(Ordering::Relaxed) {
        return;
    }
    let time = paint(&clock[11.min(clock.len())..], "\x1b[38;2;98;114;164m");
    let source = if tag.is_empty() {
        paint("·", "\x1b[38;2;68;71;90m")
    } else {
        paint(tag, tag_color(tag))
    };
    let body = paint(text, message_color(text));
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "  {time}  {source}  {body}");
    let _ = out.flush();
}

fn paint(text: &str, color: &str) -> String {
    if ANSI.load(Ordering::Relaxed) {
        format!("{color}{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn tag_color(tag: &str) -> &'static str {
    if tag.contains("下载") {
        "\x1b[38;2;80;250;123m"
    } else if tag.contains("题录") {
        "\x1b[38;2;139;233;253m"
    } else if tag.contains("扫描") {
        "\x1b[38;2;255;184;108m"
    } else {
        "\x1b[38;2;189;147;249m"
    }
}

fn message_color(text: &str) -> &'static str {
    if text.contains("失败")
        || text.contains("无法")
        || text.contains("错误")
        || text.contains("禁止")
        || text.contains("中断")
        || text.contains("没有连")
    {
        "\x1b[38;2;255;85;85m"
    } else if text.contains("暂停")
        || text.contains("停着")
        || text.contains("无 PDF")
        || text.contains("无PDF")
    {
        "\x1b[38;2;241;250;140m"
    } else {
        "\x1b[38;2;248;248;242m"
    }
}

fn prepare_console() {
    CONSOLE.store(true, Ordering::Relaxed);
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(kind: u32) -> *mut core::ffi::c_void;
        fn GetConsoleMode(handle: *mut core::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut core::ffi::c_void, mode: u32) -> i32;
        fn SetConsoleOutputCP(codepage: u32) -> i32;
        fn SetConsoleTitleW(title: *const u16) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFFFFF5;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    unsafe {
        SetConsoleOutputCP(65001);
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(handle, &mut mode) != 0 {
            let next = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            if SetConsoleMode(handle, next) != 0 {
                ANSI.store(true, Ordering::Relaxed);
            }
        }
        let title: Vec<u16> = "CNKI-DB".encode_utf16().chain(std::iter::once(0)).collect();
        SetConsoleTitleW(title.as_ptr());
    }
}

fn stamp() -> String {
    #[repr(C)]
    struct LocalTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(out: *mut LocalTime);
    }
    let mut time = LocalTime {
        year: 0,
        month: 0,
        dow: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        millis: 0,
    };
    unsafe {
        GetLocalTime(&mut time);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        time.year, time.month, time.day, time.hour, time.minute, time.second, time.millis
    )
}
