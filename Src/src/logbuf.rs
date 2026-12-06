use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;

use crate::error::{Error, Result};
use crate::paths;

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static FILE: Mutex<Option<File>> = Mutex::new(None);

pub fn open() -> Result<()> {
    let path = paths::runtime_dir().join("info.log");
    let file = File::create(&path).map_err(|err| {
        Error::msg(format!("无法写入 {}: {err}", path.display()))
    })?;
    *FILE.lock().unwrap_or_else(|err| err.into_inner()) = Some(file);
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
    guard.push_back(shown);
    drop(guard);
    let tag = match crate::lane::current() {
        Some(id) => format!("{} ", crate::lane::tag(id)),
        None => String::new(),
    };
    let mut file = FILE.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(handle) = file.as_mut() {
        let _ = writeln!(handle, "{} {tag}{text}", stamp());
        let _ = handle.flush();
    }
}

pub fn snapshot() -> Vec<String> {
    LOG.lock()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .cloned()
        .collect()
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
