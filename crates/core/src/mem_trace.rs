//! 进程内存跟踪。
//!
//! 默认关闭、零开销；设置环境变量 `MYTERM_MEM_TRACE=1` 后，在启动/窗口/终端
//! 创建等关键节点记录一次进程内存快照，输出到 `target: "mem_trace"`，用于
//! 定位“一打开就占几百 MB”是哪个阶段涨上去的。
//!
//! 用法：
//! ```text
//! set MYTERM_MEM_TRACE=1
//! myterm.exe
//! ```
//! 然后看日志里 `target=mem_trace` 的行。

use std::sync::OnceLock;

/// 环境变量开关。
pub const ENV_VAR: &str = "MYTERM_MEM_TRACE";

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var(ENV_VAR)
            .map(|value| matches!(value.trim(), "1" | "true" | "yes"))
            .unwrap_or(false)
    })
}

/// 记录一个节点的内存快照（单位 MB）。
pub fn log(label: &str) {
    if !enabled() {
        return;
    }
    let Memory { working_set, private, virtual_bytes } = snapshot();
    tracing::info!(
        target: "mem_trace",
        label,
        ws_mb = working_set / 1_048_576,
        private_mb = private / 1_048_576,
        virt_mb = virtual_bytes / 1_048_576,
        "进程内存快照"
    );
}

#[derive(Default)]
struct Memory {
    working_set: u64,
    private: u64,
    virtual_bytes: u64,
}

/// 只在首次调用该 `label` 时记录（用于每帧都会执行的位置，比如首帧渲染）。
pub fn log_once(label: &'static str) {
    if !enabled() {
        return;
    }
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<Vec<&'static str>>> =
        std::sync::OnceLock::new();
    let logged = LOGGED.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    {
        let mut logged = logged.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if logged.contains(&label) {
            return;
        }
        logged.push(label);
    }
    log(label);
}

#[cfg(target_os = "windows")]
fn snapshot() -> Memory {
    use std::mem::{size_of, zeroed};

    /// `PROCESS_MEMORY_COUNTERS_EX`（与 Win32 结构体逐字段对齐）。
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            process: isize,
            counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    // SAFETY: 只查询本进程的内存计数，结构体布局与 PROCESS_MEMORY_COUNTERS_EX 一致。
    let mut counters: ProcessMemoryCountersEx = unsafe { zeroed() };
    counters.cb = size_of::<ProcessMemoryCountersEx>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        return Memory::default();
    }

    Memory {
        working_set: counters.working_set_size as u64,
        private: counters.private_usage as u64,
        // 虚拟地址空间保留量：PrivateUsage 不含保留页，这里只报提交量，
        // 保留量交给外部工具（VMMap）看。
        virtual_bytes: 0,
    }
}

#[cfg(not(target_os = "windows"))]
fn snapshot() -> Memory {
    // 其它平台暂不跟踪，避免引入额外依赖。
    Memory::default()
}