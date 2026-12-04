use std::collections::VecDeque;
use std::sync::Mutex;

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

pub fn line(msg: impl Into<String>) {
    let mut text = msg.into().replace(['\r', '\n'], " ");
    if text.chars().count() > 240 {
        text = text.chars().take(240).collect();
    }
    let mut guard = LOG.lock().unwrap_or_else(|err| err.into_inner());
    if guard.len() >= 200 {
        guard.pop_front();
    }
    guard.push_back(text);
}

pub fn snapshot() -> Vec<String> {
    LOG.lock()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .cloned()
        .collect()
}
