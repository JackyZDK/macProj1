//! 网卡性能监控：采样各接口累计收发计数，按时间差换算实时速率，并保留最近 60 秒历史。
//!
//! 采样来源（macOS）：`netstat -ibn` 中的 `<Link#N>` 行，携带整接口累计收发字节/包/错误数。
//! 同一接口还会按地址展开多行（IPv4/IPv6），其计数与 Link 行重复，故只取 Link 行，
//! 并且只从行尾 7 列（Ipkts Ierrs Ibytes Opkts Oerrs Obytes Coll）取值——Address 列为空时
//! 列会左移，从行尾取可规避该差异。
//!
//! Windows：暂未实现（返回空表，界面给出提示），标注"待验证"。

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// 速率历史保留的采样点数（每秒一次，即最近 60 秒）。
pub const HISTORY_LEN: usize = 60;

/// 单个接口的累计计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IfCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

impl IfCounters {
    pub fn errors(&self) -> u64 {
        self.rx_errors.saturating_add(self.tx_errors)
    }
}

/// 实时速率（字节/秒）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Rate {
    pub rx_bps: f64,
    pub tx_bps: f64,
}

/// 性能监控器：保存上次采样快照、当前速率与 60 秒历史。
pub struct PerfMonitor {
    prev: Option<(Instant, HashMap<String, IfCounters>)>,
    rates: HashMap<String, Rate>,
    history: HashMap<String, VecDeque<(f64, f64)>>,
    totals: HashMap<String, IfCounters>,
}

impl Default for PerfMonitor {
    fn default() -> Self {
        Self {
            prev: None,
            rates: HashMap::new(),
            history: HashMap::new(),
            totals: HashMap::new(),
        }
    }
}

impl PerfMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// 距上次采样已满 `interval` 时重新采样并更新速率/历史；返回是否发生了采样。
    /// 首次调用只建立基线（无速率），第二次起才有数据。
    pub fn tick(&mut self, interval: Duration) -> bool {
        let now = Instant::now();
        if let Some((t, _)) = &self.prev {
            if now.duration_since(*t) < interval {
                return false;
            }
        }
        let cur = sample_counters();

        if let Some((t, prev)) = &self.prev {
            let dt = now.duration_since(*t).as_secs_f64().max(0.001);
            self.rates.clear();
            for (name, c) in &cur {
                let Some(p) = prev.get(name) else { continue };
                let rate = Rate {
                    rx_bps: c.rx_bytes.saturating_sub(p.rx_bytes) as f64 / dt,
                    tx_bps: c.tx_bytes.saturating_sub(p.tx_bytes) as f64 / dt,
                };
                self.rates.insert(name.clone(), rate);
                let h = self.history.entry(name.clone()).or_default();
                h.push_back((rate.rx_bps, rate.tx_bps));
                while h.len() > HISTORY_LEN {
                    h.pop_front();
                }
            }
            // 接口消失（关闭/拔出）后不再保留旧序列。
            self.history.retain(|k, _| cur.contains_key(k));
            self.rates.retain(|k, _| cur.contains_key(k));
        }

        self.totals = cur.clone();
        self.prev = Some((now, cur));
        true
    }

    pub fn rate(&self, name: &str) -> Rate {
        self.rates.get(name).copied().unwrap_or_default()
    }

    pub fn totals(&self, name: &str) -> IfCounters {
        self.totals.get(name).copied().unwrap_or_default()
    }

    /// 全部接口当前速率之和（系统整体）。
    pub fn total_rate(&self) -> Rate {
        let mut r = Rate::default();
        for v in self.rates.values() {
            r.rx_bps += v.rx_bps;
            r.tx_bps += v.tx_bps;
        }
        r
    }

    /// 指定接口的速率历史，元素为 (下行, 上行) 字节/秒。
    pub fn history(&self, name: &str) -> Option<&VecDeque<(f64, f64)>> {
        self.history.get(name)
    }
}

/// 采样全部接口当前的累计计数（接口名 -> 计数）。
pub fn sample_counters() -> HashMap<String, IfCounters> {
    #[cfg(target_os = "macos")]
    {
        sample_macos()
    }
    #[cfg(not(target_os = "macos"))]
    {
        HashMap::new()
    }
}

#[cfg(target_os = "macos")]
fn sample_macos() -> HashMap<String, IfCounters> {
    let mut map = HashMap::new();
    let Ok(out) = std::process::Command::new("netstat").arg("-ibn").output() else {
        return map;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        // Name Mtu Network Address ...：只取链路汇总行（多地址行的计数重复）。
        if toks.len() < 10 || !toks[2].starts_with("<Link#") {
            continue;
        }
        // 行尾固定 7 列：Ipkts Ierrs Ibytes Opkts Oerrs Obytes Coll。
        let tail = &toks[toks.len() - 7..];
        let nums: Option<Vec<u64>> = tail.iter().map(|t| t.parse::<u64>().ok()).collect();
        let Some(n) = nums else { continue };
        let name = toks[0].trim_end_matches('*').to_string();
        map.insert(
            name,
            IfCounters {
                rx_packets: n[0],
                rx_errors: n[1],
                rx_bytes: n[2],
                tx_packets: n[3],
                tx_errors: n[4],
                tx_bytes: n[5],
            },
        );
    }
    map
}

/// 速率格式化：自适应 B/s / KB/s / MB/s / GB/s。
pub fn fmt_rate(bps: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    if !bps.is_finite() || bps < KB {
        format!("{:.0} B/s", bps.max(0.0))
    } else if bps < MB {
        format!("{:.1} KB/s", bps / KB)
    } else if bps < GB {
        format!("{:.2} MB/s", bps / MB)
    } else {
        format!("{:.2} GB/s", bps / GB)
    }
}

/// 累计字节格式化：自适应 B / KB / MB / GB / TB。
pub fn fmt_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f < KB {
        format!("{} B", n)
    } else if f < KB * KB {
        format!("{:.1} KB", f / KB)
    } else if f < KB * KB * KB {
        format!("{:.1} MB", f / (KB * KB))
    } else if f < KB * KB * KB * KB {
        format!("{:.2} GB", f / (KB * KB * KB))
    } else {
        format!("{:.2} TB", f / (KB * KB * KB * KB))
    }
}
