use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Meter {
    pub cpu: f32,
    pub memory: u64,
    pub disk_read: f64,
    pub disk_write: f64,
    pub net_in: f64,
    pub net_out: f64,
}

struct Prev {
    at: Instant,
    cpu: u64,
    read: u64,
    write: u64,
    net_in: u32,
    net_out: u32,
    shown: Meter,
}

static PREV: Mutex<Option<Prev>> = Mutex::new(None);

pub fn sample() -> Meter {
    let cpu_now = process_cpu_ticks();
    let (read, write) = process_io();
    let memory = process_memory();
    let (net_in, net_out) = net_octets().unwrap_or((0, 0));
    let now = Instant::now();
    let mut slot = PREV.lock().unwrap_or_else(|err| err.into_inner());
    let meter = if let Some(prev) = slot.as_ref() {
        let elapsed = now.saturating_duration_since(prev.at).as_secs_f64();
        if elapsed < 0.2 {
            let mut kept = prev.shown;
            kept.memory = memory;
            return kept;
        }
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1) as f64;
        let cpu = (cpu_now.wrapping_sub(prev.cpu) as f64) / 10_000_000.0 / elapsed / cores * 100.0;
        Meter {
            cpu: cpu.clamp(0.0, 100.0) as f32,
            memory,
            disk_read: prev.read.abs_diff(read) as f64 / elapsed,
            disk_write: prev.write.abs_diff(write) as f64 / elapsed,
            net_in: net_in.wrapping_sub(prev.net_in) as f64 / elapsed,
            net_out: net_out.wrapping_sub(prev.net_out) as f64 / elapsed,
        }
    } else {
        Meter {
            cpu: 0.0,
            memory,
            disk_read: 0.0,
            disk_write: 0.0,
            net_in: 0.0,
            net_out: 0.0,
        }
    };
    *slot = Some(Prev {
        at: now,
        cpu: cpu_now,
        read,
        write,
        net_in,
        net_out,
        shown: meter,
    });
    meter
}

fn process_cpu_ticks() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessTimes(
            process: *mut core::ffi::c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }
    unsafe {
        let mut creation = 0u64;
        let mut exit = 0u64;
        let mut kernel = 0u64;
        let mut user = 0u64;
        if GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            return 0;
        }
        kernel.saturating_add(user)
    }
}

fn process_io() -> (u64, u64) {
    #[repr(C)]
    struct IoCounters {
        read_ops: u64,
        write_ops: u64,
        other_ops: u64,
        read_bytes: u64,
        write_bytes: u64,
        other_bytes: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessIoCounters(process: *mut core::ffi::c_void, counters: *mut IoCounters) -> i32;
    }
    unsafe {
        let mut counters = IoCounters {
            read_ops: 0,
            write_ops: 0,
            other_ops: 0,
            read_bytes: 0,
            write_bytes: 0,
            other_bytes: 0,
        };
        if GetProcessIoCounters(GetCurrentProcess(), &mut counters) == 0 {
            return (0, 0);
        }
        (counters.read_bytes, counters.write_bytes)
    }
}

fn process_memory() -> u64 {
    #[repr(C)]
    struct MemCounters {
        cb: u32,
        page_fault: u32,
        peak_working: usize,
        working: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_nonpaged: usize,
        quota_nonpaged: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(process: *mut core::ffi::c_void, counters: *mut MemCounters, cb: u32) -> i32;
    }
    unsafe {
        let mut counters = std::mem::zeroed::<MemCounters>();
        counters.cb = std::mem::size_of::<MemCounters>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) == 0 {
            return 0;
        }
        counters.working as u64
    }
}

fn net_octets() -> Option<(u32, u32)> {
    #[repr(C)]
    struct IfRow {
        name: [u16; 256],
        index: u32,
        kind: u32,
        mtu: u32,
        speed: u32,
        phys_len: u32,
        phys: [u8; 8],
        admin: u32,
        oper: u32,
        last_change: u32,
        in_octets: u32,
        in_ucast: u32,
        in_nucast: u32,
        in_discards: u32,
        in_errors: u32,
        in_unknown: u32,
        out_octets: u32,
        out_ucast: u32,
        out_nucast: u32,
        out_discards: u32,
        out_errors: u32,
        out_qlen: u32,
        descr_len: u32,
        descr: [u8; 256],
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetIfTable(table: *mut u8, size: *mut u32, order: i32) -> u32;
    }
    const _: () = assert!(std::mem::size_of::<IfRow>() == 860);
    unsafe {
        let mut size = 0u32;
        let _ = GetIfTable(std::ptr::null_mut(), &mut size, 0);
        if size < 4 || size > 1_048_576 {
            return None;
        }
        let words = (size as usize + 7) / 8;
        let mut buf = vec![0u64; words];
        if GetIfTable(buf.as_mut_ptr() as *mut u8, &mut size, 0) != 0 {
            return None;
        }
        let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, size as usize);
        if bytes.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
        let row_size = std::mem::size_of::<IfRow>();
        let mut inn = 0u32;
        let mut out = 0u32;
        for index in 0..count {
            let start = 4 + index * row_size;
            let end = start + row_size;
            if end > bytes.len() {
                break;
            }
            let row = &*(bytes[start..].as_ptr() as *const IfRow);
            if row.kind == 24 || (row.oper != 4 && row.oper != 5) {
                continue;
            }
            inn = inn.wrapping_add(row.in_octets);
            out = out.wrapping_add(row.out_octets);
        }
        Some((inn, out))
    }
}
