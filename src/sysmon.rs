//! 系统监控：采集 CPU 使用率、内存/磁盘占用、负载、运行时长与进程数。
//!
//! 数据来源（macOS，均通过系统命令采集，不引额外依赖）：
//! - CPU：`top -l 2 -n 0 -s 1` 的第二次采样（第一次是自启动以来的均值，不准确）
//! - 内存：`sysctl -n hw.memsize`（总量）+ `vm_stat`（active/wired/compressor 页数）
//! - 磁盘：`df -k /`
//! - 负载：`sysctl -n vm.loadavg`
//! - 运行时长：`sysctl -n kern.boottime`
//! - 进程数：`ps -A -o pid=`
//!
//! Windows：暂未实现（返回错误，界面提示"待验证"）。

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default)]
pub struct SysSnapshot {
    pub cpu_pct: f64,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
    pub mem_total: u64,
    pub mem_used: u64,
    pub disk_total: u64,
    pub disk_used: u64,
    pub uptime_secs: u64,
    pub procs: usize,
}

/// 采集一次系统快照（阻塞，CPU 采样约耗时 1 秒，界面侧应放到后台线程）。
pub fn snapshot() -> Result<SysSnapshot, String> {
    #[cfg(target_os = "macos")]
    {
        snapshot_macos()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("系统监控暂仅支持 macOS（Windows 待验证）".into())
    }
}

#[cfg(target_os = "macos")]
fn snapshot_macos() -> Result<SysSnapshot, String> {
    let mut s = SysSnapshot::default();
    s.cpu_pct = cpu_usage()?;
    let (l1, l5, l15) = load_avg()?;
    s.load1 = l1;
    s.load5 = l5;
    s.load15 = l15;
    let (total, used) = memory()?;
    s.mem_total = total;
    s.mem_used = used;
    let (d_total, d_used) = disk()?;
    s.disk_total = d_total;
    s.disk_used = d_used;
    s.uptime_secs = uptime_secs()?;
    s.procs = proc_count()?;
    Ok(s)
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("无法执行 {}: {}", cmd, e))?;
    if !out.status.success() {
        return Err(format!(
            "{} 执行失败: {}",
            cmd,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(target_os = "macos")]
fn cpu_usage() -> Result<f64, String> {
    let out = run("top", &["-l", "2", "-n", "0", "-s", "1"])?;
    let line = out
        .lines()
        .filter(|l| l.contains("CPU usage:"))
        .last()
        .ok_or("无法解析 CPU 使用率")?;
    let idle: f64 = line
        .split(',')
        .find_map(|seg| {
            seg.trim()
                .strip_suffix("% idle")
                .and_then(|v| v.trim().parse::<f64>().ok())
        })
        .ok_or("无法解析 CPU idle 百分比")?;
    Ok((100.0 - idle).clamp(0.0, 100.0))
}

#[cfg(target_os = "macos")]
fn load_avg() -> Result<(f64, f64, f64), String> {
    let out = run("sysctl", &["-n", "vm.loadavg"])?;
    let inner = out.trim().trim_start_matches('{').trim_end_matches('}');
    let nums: Vec<f64> = inner.split_whitespace().filter_map(|t| t.parse().ok()).collect();
    if nums.len() < 3 {
        return Err("无法解析系统负载".into());
    }
    Ok((nums[0], nums[1], nums[2]))
}

/// 返回 (总内存, 已用内存)。已用 = active + wired + compressor 页 × 页大小。
#[cfg(target_os = "macos")]
fn memory() -> Result<(u64, u64), String> {
    let total: u64 = run("sysctl", &["-n", "hw.memsize"])?
        .trim()
        .parse()
        .map_err(|_| "无法解析内存总量".to_string())?;

    let vm = run("vm_stat", &[])?;
    let page_size: u64 = vm
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("page size of ")
                .and_then(|r| r.split_whitespace().next())
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(4096);

    let pages = |prefix: &str| -> u64 {
        vm.lines()
            .find(|l| l.starts_with(prefix))
            .and_then(|l| l.split(':').nth(1))
            .map(|v| v.trim().trim_end_matches('.'))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    let used_pages = pages("Pages active:")
        + pages("Pages wired down:")
        + pages("Pages occupied by compressor:");
    Ok((total, used_pages * page_size))
}

/// 返回 (磁盘总容量, 已用)，单位字节。
#[cfg(target_os = "macos")]
fn disk() -> Result<(u64, u64), String> {
    let out = run("df", &["-k", "/"])?;
    let last = out.lines().last().ok_or("无法解析磁盘占用")?;
    let cols: Vec<&str> = last.split_whitespace().collect();
    if cols.len() < 3 {
        return Err("无法解析磁盘占用".into());
    }
    let total_kb: u64 = cols[1].parse().map_err(|_| "无法解析磁盘总量".to_string())?;
    let used_kb: u64 = cols[2].parse().map_err(|_| "无法解析磁盘用量".to_string())?;
    Ok((total_kb * 1024, used_kb * 1024))
}

#[cfg(target_os = "macos")]
fn uptime_secs() -> Result<u64, String> {
    let out = run("sysctl", &["-n", "kern.boottime"])?;
    let boot: u64 = out
        .split("sec = ")
        .nth(1)
        .and_then(|r| r.split(',').next())
        .and_then(|v| v.trim().parse().ok())
        .ok_or("无法解析启动时间")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(boot);
    Ok(now.saturating_sub(boot))
}

#[cfg(target_os = "macos")]
fn proc_count() -> Result<usize, String> {
    let out = run("ps", &["-A", "-o", "pid="])?;
    Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
}

/// 运行时长格式化。
pub fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = secs % 86400 / 3600;
    let m = secs % 3600 / 60;
    if d > 0 {
        format!("{} 天 {} 小时 {} 分", d, h, m)
    } else if h > 0 {
        format!("{} 小时 {} 分", h, m)
    } else {
        format!("{} 分", m)
    }
}
