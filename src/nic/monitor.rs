//! 网卡 RX/TX 连续监控。
//! Windows 用 GetIfTable2，macOS 用 netstat -ibn，Linux 用 sysfs。
//!
//! 独立连续监控模式：`run_continuous` 按可配置间隔采样，Ctrl+C 时输出
//! 平均/峰值并写 CSV（不依赖 agent/master 子网测试流程）。

use super::counter::{NicCounterReader, SystemNicCounterReader};
use crate::clock::{MonotonicClock, SystemClock};
use crate::protocol::{MonitorSample, MonitorStatusOut, MonitorStopOut};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 有效测量的最小阈值（Mbps），低于它视为没有流量
pub const MIN_VALID_RX_MBPS: f64 = 0.01;

/// 读某接口 RX/TX 累计字节。
/// 本平台读取网卡计数器的方式说明，供报告标注采样口径差异。
///
/// Windows 走 `GetIfTable2`、Linux 读 sysfs，都是进程内操作，单次开销在微秒级。
/// macOS 没有等价的 std 接口，每个采样点都要 fork 一个 `netstat -ibn` 并全表
/// 解析：**均值不受系统性偏差影响**（相邻样本的滞后相消），但子进程延迟的抖动
/// 会直接进入 `interval_ms`，从而放大 5 秒滚动窗口的 P10 离散度；而且这个延迟
/// 与系统负载正相关，恰好在高吞吐时最大。
///
/// 目标平台是 Windows，macOS 主要用于开发与旁路验证，因此这里不引入 libc 去调
/// `NET_RT_IFLIST2`，而是把差异如实写进报告，让读数的人知道该怎么解读抖动。
pub fn counter_source_caveat() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        Some(
            "本机为 macOS：网卡计数器经由 netstat 子进程逐次采样，采样间隔抖动高于 \
             Windows（GetIfTable2）与 Linux（sysfs），RX-P10 的离散度会被放大。\
             判定边界附近的 UNSTABLE 结果建议在 Windows 上复测。",
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn read_counters(iface: &str) -> Result<(u64, u64), String> {
    #[cfg(windows)]
    {
        super::scan_windows::counters(iface)
    }
    #[cfg(target_os = "macos")]
    {
        counters_macos(iface)
    }
    #[cfg(target_os = "linux")]
    {
        if !linux_iface_component(iface) {
            return Err(format!("Linux 网卡名 {iface:?} 不是安全的路径组件"));
        }
        let base = std::path::Path::new("/sys/class/net")
            .join(iface)
            .join("statistics");
        let rx = std::fs::read_to_string(base.join("rx_bytes"))
            .map_err(|e| format!("读取 {iface} rx_bytes 失败: {e}"))?
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("解析 {iface} rx_bytes 失败: {e}"))?;
        let tx = std::fs::read_to_string(base.join("tx_bytes"))
            .map_err(|e| format!("读取 {iface} tx_bytes 失败: {e}"))?
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("解析 {iface} tx_bytes 失败: {e}"))?;
        Ok((rx, tx))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = iface;
        Err("平台不支持网卡计数器".into())
    }
}

#[cfg(target_os = "linux")]
fn linux_iface_component(iface: &str) -> bool {
    !iface.is_empty()
        && iface.len() <= 15
        && iface != "."
        && iface != ".."
        && !iface.chars().any(char::is_control)
        && !iface.contains(['/', '\\'])
}

pub fn read_rx_bytes(iface: &str) -> Result<u64, String> {
    SystemNicCounterReader
        .read_counters(iface)
        .map(|(rx, _)| rx)
}

#[cfg(target_os = "macos")]
fn counters_macos(iface: &str) -> Result<(u64, u64), String> {
    use crate::util::run_cmd;
    use std::time::Duration;
    let text = cached_netstat(&NETSTAT_CACHE, NETSTAT_CACHE_TTL, || {
        run_cmd("netstat", &["-ibn"], Duration::from_secs(10)).stdout
    });
    parse_netstat_counters(&text, iface)
}

/// 一次 `netstat -ibn` 的输出对**所有**接口都有效，所以并发的采样线程共用一份。
///
/// 一路监控对一次 fork 时这不是问题；控制台现在允许同时看 8 块网卡，同一拍就是
/// 8 个子进程，而在 macOS 上这份开销恰好落在灌包最忙的时候（见
/// `counter_source_caveat`）。窗口取最小采样间隔的一半：同一拍里的几路必然
/// 共用同一次读数，跨拍必然重取——不会把上一拍的计数当成这一拍的，
/// 那会让速率算出 0。
#[cfg(any(target_os = "macos", test))]
const NETSTAT_CACHE_TTL: Duration = Duration::from_millis(100);
#[cfg(target_os = "macos")]
static NETSTAT_CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

/// 带时间窗的共享读数。整个「查缓存 → 取数 → 写缓存」都在锁里：同一拍的几路
/// 里只有第一路真的去取，其余几路等它写完直接拿走，而不是各取一次。
#[cfg(any(target_os = "macos", test))]
fn cached_netstat<F: FnOnce() -> String>(
    cache: &Mutex<Option<(Instant, String)>>,
    ttl: Duration,
    fetch: F,
) -> String {
    let mut cache = crate::util::lock_recover(cache);
    if let Some((at, text)) = cache.as_ref() {
        if at.elapsed() < ttl {
            return text.clone();
        }
    }
    let text = fetch();
    *cache = Some((Instant::now(), text.clone()));
    text
}

/// netstat -ibn 的 <Link#N> 行含全接口计数；
/// 列可能因 Address 空缺而移位，取尾部固定位置：
/// ... Ipkts Ierrs Ibytes Opkts Oerrs Obytes Coll => Ibytes = cols[len-5]
#[cfg(test)]
pub fn parse_netstat_ib(text: &str, iface: &str) -> Result<u64, String> {
    parse_netstat_counters(text, iface).map(|(rx, _)| rx)
}

#[cfg(any(target_os = "macos", test))]
pub fn parse_netstat_counters(text: &str, iface: &str) -> Result<(u64, u64), String> {
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        if cols[0] != iface || !line.contains("<Link#") {
            continue;
        }
        let rx_idx = cols.len() - 5;
        let tx_idx = cols.len() - 2;
        let rx = cols[rx_idx]
            .parse::<u64>()
            .map_err(|_| format!("解析 Ibytes 失败: {line}"));
        let tx = cols[tx_idx]
            .parse::<u64>()
            .map_err(|_| format!("解析 Obytes 失败: {line}"));
        return Ok((rx?, tx?));
    }
    Err(format!("netstat 输出中找不到接口 {iface}"))
}

struct StopSignal {
    requested_at: Mutex<Option<Instant>>,
    wake: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            requested_at: Mutex::new(None),
            wake: Condvar::new(),
        }
    }

    fn request_stop(&self, now: Instant) -> Instant {
        let mut state = self.requested_at.lock().unwrap_or_else(|e| e.into_inner());
        let requested_at = *state.get_or_insert(now);
        drop(state);
        self.wake.notify_all();
        requested_at
    }

    /// 等待下一个采样周期；被停止请求唤醒时返回报告截止时刻。
    fn wait_timeout(&self, timeout: Duration) -> Option<Instant> {
        let requested_at = self.requested_at.lock().unwrap_or_else(|e| e.into_inner());
        if requested_at.is_some() {
            return *requested_at;
        }
        let (requested_at, _) = self
            .wake
            .wait_timeout_while(requested_at, timeout, |requested_at| requested_at.is_none())
            .unwrap_or_else(|e| e.into_inner());
        *requested_at
    }

    fn requested_at(&self) -> Option<Instant> {
        *self.requested_at.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct CounterState {
    rx: u64,
    tx: u64,
    /// 计数可能 32 位回绕（见 `NicCounterReader::may_wrap_at_32_bits`）。
    wraps_at_32_bits: bool,
    /// 字节差的基准时刻，只能在成功读取计数器后推进。
    baseline_at: Instant,
    /// 最近一次读取尝试的时刻，用于描述失败样本自身的采样间隔。
    attempted_at: Instant,
}

struct MonitorLoopContext {
    stop: Arc<StopSignal>,
    samples: Arc<Mutex<Vec<MonitorSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
    /// 已经发生过的错误总数（含被裁掉的）。
    ///
    /// 必须和 `errors` 的长度分开记：网卡被拔掉时每一拍都会推一条错误，
    /// 一路长跑的监控能攒出几万条一模一样的字符串，而消费侧只用得上
    /// `latest_error` 和一个计数。裁掉正文、保住计数。
    errors_total: Arc<AtomicU64>,
    /// 计数可能 32 位回绕（见 `NicCounterReader::may_wrap_at_32_bits`）。
    wraps_at_32_bits: bool,
}

/// 32 位计数器补一圈之后，折算速率超过它就不当回绕、仍按复位处理。
///
/// 2^32 字节在 1 秒采样周期里是 34 Gbit；被测链路最高万兆，取两倍半的余量。
/// 复位（接口重启归零）补一圈通常会折算出几十 Gbit/s，落在这条线以上。
const MAX_PLAUSIBLE_WRAP_BPS: f64 = 25e9;

/// 相邻两次读数之间的字节增量；`None` = 计数倒退且不是 32 位回绕（复位）。
fn counter_delta(previous: u64, current: u64, wraps_at_32_bits: bool, dt_secs: f64) -> Option<u64> {
    if current >= previous {
        return Some(current - previous);
    }
    let fits_32 = previous <= u64::from(u32::MAX) && current <= u64::from(u32::MAX);
    if !wraps_at_32_bits || !fits_32 {
        return None;
    }
    let wrapped = current + (1u64 << 32) - previous;
    (wrapped as f64 * 8.0 / dt_secs <= MAX_PLAUSIBLE_WRAP_BPS).then_some(wrapped)
}

/// `errors` 里最多保留多少条。只有最后一条会被展示，留一小段是为了
/// 出问题时还能看出「一直是同一个错」还是「错在变」。
const MONITOR_MAX_KEPT_ERRORS: usize = 200;

fn millis_u64(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

/// 将一次计数器读取转换为样本。
///
/// 读取失败时只推进 `attempted_at`，保留字节和 `baseline_at`。这样恢复读取
/// 的字节差与时间差覆盖相同的完整区间，不会把多个周期的流量除以单个周期。
fn record_counter_result(
    result: Result<(u64, u64), String>,
    now: Instant,
    t0: Instant,
    state: &mut CounterState,
) -> (MonitorSample, Option<String>) {
    let elapsed_ms = millis_u64(now.duration_since(t0));
    match result {
        Ok((rx, tx)) => {
            let measured = now.duration_since(state.baseline_at);
            let dt = measured.as_secs_f64().max(0.001);
            let deltas = counter_delta(state.rx, rx, state.wraps_at_32_bits, dt)
                .zip(counter_delta(state.tx, tx, state.wraps_at_32_bits, dt));
            let counters_ok = deltas.is_some();
            let (rx_delta, tx_delta) = deltas.unwrap_or((0, 0));
            let error = if counters_ok {
                String::new()
            } else {
                format!(
                    "接口计数器回退/reset: RX {}->{}, TX {}->{}",
                    state.rx, rx, state.tx, tx
                )
            };

            // 即使计数器发生 reset，本次读取仍可作为下一次采样的新基准。
            state.rx = rx;
            state.tx = tx;
            state.baseline_at = now;
            state.attempted_at = now;

            let reported_error = (!error.is_empty()).then(|| error.clone());
            (
                MonitorSample {
                    elapsed_ms,
                    interval_ms: millis_u64(measured).max(1),
                    rx_bytes: rx,
                    tx_bytes: tx,
                    rx_delta_bytes: rx_delta,
                    tx_delta_bytes: tx_delta,
                    rx_mbps: rx_delta as f64 * 8.0 / dt / 1_000_000.0,
                    tx_mbps: tx_delta as f64 * 8.0 / dt / 1_000_000.0,
                    valid: counters_ok,
                    error,
                },
                reported_error,
            )
        }
        Err(error) => {
            let attempted_interval = now.duration_since(state.attempted_at);
            state.attempted_at = now;
            (
                MonitorSample {
                    elapsed_ms,
                    interval_ms: millis_u64(attempted_interval).max(1),
                    valid: false,
                    error: error.clone(),
                    ..Default::default()
                },
                Some(error),
            )
        }
    }
}

fn run_monitor_loop<F>(
    context: MonitorLoopContext,
    start_rx: u64,
    start_tx: u64,
    t0: Instant,
    interval: Duration,
    clock: &dyn MonotonicClock,
    mut reader: F,
) where
    F: FnMut() -> Result<(u64, u64), String>,
{
    let mut state = CounterState {
        rx: start_rx,
        tx: start_tx,
        wraps_at_32_bits: context.wraps_at_32_bits,
        baseline_at: t0,
        attempted_at: t0,
    };

    loop {
        let stop_on_wake = context.stop.wait_timeout(interval);
        // 停止唤醒也进行一次读取，结算尚未满一个周期的最后部分区间。
        let result = reader();
        let observed_at = clock.now();
        let stop_after_read = stop_on_wake.or_else(|| context.stop.requested_at());
        // 终采样以 stop 请求时刻为截止，读取计数器和 join 的开销不进入样本时长。
        let sample_at = stop_after_read
            .filter(|requested_at| *requested_at <= observed_at)
            .unwrap_or(observed_at);
        let (sample, error) = record_counter_result(result, sample_at, t0, &mut state);
        if let Some(error) = error {
            context.errors_total.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut errors) = context.errors.lock() {
                errors.push(error);
                while errors.len() > MONITOR_MAX_KEPT_ERRORS {
                    errors.remove(0);
                }
            }
        }
        if let Ok(mut samples) = context.samples.lock() {
            samples.push(sample);
        }

        // 停止发生在本次读取完成之前时，当前读取就是终采样。若停止恰好
        // 发生在读取完成之后，则再循环一次，由已置位信号触发真正的终采样。
        let requested_at = stop_after_read.or_else(|| context.stop.requested_at());
        if requested_at.is_some_and(|requested_at| requested_at <= observed_at) {
            break;
        }
    }
}

struct MonEntry {
    iface: String,
    /// 资源归属。空字符串表示旧调用点创建的无 owner 监控。
    owner_id: String,
    /// 此 entry 自身的租约；0 表示由 `sweep` 传入的 legacy 上限决定。
    lease_secs: u64,
    start_rx: u64,
    start_tx: u64,
    t0: Instant,
    /// 最近一次被 `status()` 问过的时刻，`sweep` 用它算年龄。
    ///
    /// 租约从**最后一次活动**起算而不是从 `t0` 起算，这样它就是一个心跳
    /// 而不是一个绝对上限：还有人在看的监控不会被掐掉，而调用方进程猝死
    /// （关终端、被 kill、崩溃）之后没人再来问，一个租约周期内就会被回收。
    /// 从不轮询 status 的调用方（执行链路）行为不变——`last_touch` 就等于 `t0`。
    last_touch: Instant,
    /// 已发生的错误总数，含 `errors` 里被裁掉的部分。
    errors_total: Arc<AtomicU64>,
    stop: Arc<StopSignal>,
    samples: Arc<Mutex<Vec<MonitorSample>>>,
    errors: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

/// RX/TX 连续监控注册表（agent 端与主控本地共用）
pub struct MonitorMgr {
    inner: Mutex<HashMap<String, MonEntry>>,
    seq: AtomicU64,
    clock: Arc<dyn MonotonicClock>,
    reader: Arc<dyn NicCounterReader>,
}

impl Default for MonitorMgr {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorMgr {
    pub fn new() -> Self {
        Self::with_dependencies(Arc::new(SystemClock), Arc::new(SystemNicCounterReader))
    }

    /// Construct a monitor registry with injectable time and counter sources.
    ///
    /// The default [`Self::new`] constructor remains the production path; this
    /// constructor is intentionally small so tests can model clock movement
    /// and interface failures without sleeping or touching an OS interface.
    pub fn with_dependencies(
        clock: Arc<dyn MonotonicClock>,
        reader: Arc<dyn NicCounterReader>,
    ) -> Self {
        MonitorMgr {
            inner: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
            clock,
            reader,
        }
    }

    /// 旧调用点兼容包装；自动化路径使用带 owner/lease 的 start_owned。
    #[allow(dead_code)]
    pub fn start(&self, iface: &str, interval_ms: u64) -> Result<String, String> {
        self.start_owned(iface, interval_ms, "", 0)
    }

    /// 启动带资源归属和动态租约的连续监控。
    ///
    /// `owner_id` 用于一个测试单元结束或异常退出时批量回收监控；`lease_secs`
    /// 为 0 时保持旧行为，由 agent 调用 `sweep` 时传入的 legacy 上限兜底。
    pub fn start_owned(
        &self,
        iface: &str,
        interval_ms: u64,
        owner_id: &str,
        lease_secs: u64,
    ) -> Result<String, String> {
        if lease_secs > 0
            && self
                .clock
                .now()
                .checked_add(Duration::from_secs(lease_secs))
                .is_none()
        {
            return Err(format!(
                "monitor lease_secs={lease_secs} 过大，无法表示截止时间"
            ));
        }
        let (start_rx, start_tx) = self.reader.read_counters(iface)?;
        let interval_ms = interval_ms.clamp(200, 5_000);
        let id = format!("mon{}", self.seq.fetch_add(1, Ordering::SeqCst));
        let stop = Arc::new(StopSignal::new());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_total = Arc::new(AtomicU64::new(0));
        let stop_thread = Arc::clone(&stop);
        let samples_thread = Arc::clone(&samples);
        let errors_thread = Arc::clone(&errors);
        let errors_total_thread = Arc::clone(&errors_total);
        let iface_thread = iface.to_string();
        let t0 = self.clock.now();
        let clock_thread = Arc::clone(&self.clock);
        let reader_thread = Arc::clone(&self.reader);
        let wraps_at_32_bits = self.reader.may_wrap_at_32_bits();
        let handle = std::thread::spawn(move || {
            run_monitor_loop(
                MonitorLoopContext {
                    stop: stop_thread,
                    samples: samples_thread,
                    errors: errors_thread,
                    errors_total: errors_total_thread,
                    wraps_at_32_bits,
                },
                start_rx,
                start_tx,
                t0,
                Duration::from_millis(interval_ms),
                clock_thread.as_ref(),
                || reader_thread.read_counters(&iface_thread),
            );
        });
        self.inner.lock().unwrap().insert(
            id.clone(),
            MonEntry {
                iface: iface.to_string(),
                owner_id: owner_id.to_string(),
                lease_secs,
                start_rx,
                start_tx,
                t0,
                last_touch: t0,
                errors_total,
                stop,
                samples,
                errors,
                handle: Some(handle),
            },
        );
        Ok(id)
    }

    /// 返回运行中 monitor 的最近一次样本，不停止采样线程。
    ///
    /// `latest_sample` 直接来自 OS 累计字节计数器的相邻差值，可用于实时日志；
    /// 完整统计和覆盖率仍应以 `stop` 返回的全部样本为准。
    /// 查询一路监控的当前状态，**并把它当成一次心跳**。
    ///
    /// 每次查询都刷新 `last_touch`，`sweep` 据此判定租约是否到期。因此
    /// 「还有人在看」的监控永远不会被回收，而调用方进程一旦消失（关终端、
    /// 被 kill、崩溃），一个租约周期之后 agent 就会自己把它收掉。
    pub fn status(&self, id: &str) -> Result<MonitorStatusOut, String> {
        let mut entries = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.clock.now();
        let entry = entries
            .get_mut(id)
            .ok_or_else(|| format!("监控 ID 不存在: {id}"))?;
        entry.last_touch = now;
        let samples = entry.samples.lock().unwrap_or_else(|e| e.into_inner());
        let errors = entry.errors.lock().unwrap_or_else(|e| e.into_inner());
        Ok(MonitorStatusOut {
            id: id.to_string(),
            iface: entry.iface.clone(),
            sample_count: samples.len(),
            latest_sample: samples.last().cloned(),
            // 报总数而不是 `errors.len()`：正文被 MONITOR_MAX_KEPT_ERRORS 裁过。
            error_count: entry.errors_total.load(Ordering::SeqCst) as usize,
            latest_error: errors.last().cloned().unwrap_or_default(),
        })
    }

    /// Return the monitor IDs currently registered to an owner.
    pub fn resource_ids_for_owner(&self, owner_id: &str) -> Vec<String> {
        let entries = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<String> = entries
            .iter()
            .filter(|(_, entry)| entry.owner_id == owner_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// 返回 monitor 自启动起的单调时钟毫秒数。
    /// 供 `/monitor/start` 响应回传，让主控把远端 monitor 零点
    /// 对齐到 leg epoch，避免用 RPC 往返中点猜测引入空闲时间。
    pub fn elapsed_ms(&self, id: &str) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .map(|entry| {
                self.clock
                    .now()
                    .saturating_duration_since(entry.t0)
                    .as_millis()
                    .min(u64::MAX as u128) as u64
            })
    }

    pub fn stop(&self, id: &str) -> Result<MonitorStopOut, String> {
        let mut e = self
            .inner
            .lock()
            .unwrap()
            .remove(id)
            .ok_or_else(|| format!("监控 ID 不存在: {id}"))?;
        // 以调用 stop 的时刻作为报告截止点，终采样读取和 join 的开销不计入时长。
        let stopped_at = e.stop.request_stop(self.clock.now());
        let thread_panicked = e.handle.take().is_some_and(|handle| handle.join().is_err());
        let secs = stopped_at.duration_since(e.t0).as_secs_f64().max(0.001);
        let samples = e.samples.lock().unwrap().clone();
        let mut errors = e.errors.lock().unwrap().clone();
        if thread_panicked {
            errors.push(format!("{} 采样线程异常退出", e.iface));
        }
        let mut rx_delta: u64 = samples
            .iter()
            .filter(|s| s.valid)
            .map(|s| s.rx_delta_bytes)
            .sum();
        let mut tx_delta: u64 = samples
            .iter()
            .filter(|s| s.valid)
            .map(|s| s.tx_delta_bytes)
            .sum();
        // 正常路径由线程终采样结算；仅在线程未产出任何样本时兜底直读。
        if samples.is_empty() {
            match self.reader.read_counters(&e.iface) {
                Ok((rx, tx)) => {
                    rx_delta = rx.saturating_sub(e.start_rx);
                    tx_delta = tx.saturating_sub(e.start_tx);
                }
                Err(error) => {
                    errors.push(format!("{} 停止时无法读取计数器: {error}", e.iface));
                }
            }
        }
        Ok(MonitorStopOut {
            avg_mbps: rx_delta as f64 * 8.0 / secs / 1_000_000.0,
            tx_avg_mbps: tx_delta as f64 * 8.0 / secs / 1_000_000.0,
            seconds: secs,
            bytes: rx_delta,
            tx_bytes: tx_delta,
            samples,
            errors,
        })
    }

    /// 停止指定 owner 的全部监控。
    ///
    /// 先同时唤醒全部匹配监控，再逐项 join/结算，因此多个端点不会串行各等
    /// 一个采样周期；一个 entry 的失败也不会阻止其余资源回收。
    pub fn stop_owner(&self, owner_id: &str) -> Vec<(String, Result<MonitorStopOut, String>)> {
        let mut targets: Vec<(String, Arc<StopSignal>)> = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter(|(_, entry)| entry.owner_id == owner_id)
                .map(|(id, entry)| (id.clone(), Arc::clone(&entry.stop)))
                .collect()
        };
        targets.sort_by(|(left, _), (right, _)| left.cmp(right));
        let stopped_at = self.clock.now();
        for (_, stop) in &targets {
            stop.request_stop(stopped_at);
        }
        targets
            .into_iter()
            .map(|(id, _)| id)
            .map(|id| {
                let result = self.stop(&id);
                (id, result)
            })
            .collect()
    }
    /// 停止全部监控（Agent 退出清理用）。
    pub fn stop_all(&self) -> Vec<(String, Result<MonitorStopOut, String>)> {
        let mut targets: Vec<(String, Arc<StopSignal>)> = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .map(|(id, entry)| (id.clone(), Arc::clone(&entry.stop)))
                .collect()
        };
        targets.sort_by(|(left, _), (right, _)| left.cmp(right));
        let stopped_at = self.clock.now();
        for (_, stop) in &targets {
            stop.request_stop(stopped_at);
        }
        targets
            .into_iter()
            .map(|(id, _)| id)
            .map(|id| {
                let result = self.stop(&id);
                (id, result)
            })
            .collect()
    }

    /// 清理租约过期的监控。
    ///
    /// 新 entry 使用自身 `lease_secs`；旧调用点以 0 表示未设置租约，继续使用
    /// 调用方传入的 `legacy_max_age`，避免固定短 TTL 误杀合法的长时间测试。
    ///
    /// 年龄从 `last_touch`（最近一次 `status()`）起算，不是从 `t0` 起算：
    /// 租约因此是心跳而非绝对上限。从不轮询 status 的调用方 `last_touch == t0`，
    /// 行为与从前完全一致。
    pub fn sweep(&self, legacy_max_age: std::time::Duration) {
        let now = self.clock.now();
        let expired: Vec<String> = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter(|(_, e)| {
                    let max_age = if e.lease_secs == 0 {
                        legacy_max_age
                    } else {
                        Duration::from_secs(e.lease_secs)
                    };
                    now.saturating_duration_since(e.last_touch) >= max_age
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in expired {
            let _ = self.stop(&id);
        }
    }
}

// ---------------- 独立连续监控（不依赖 agent/master 子网测试流程） ----------------

pub struct ContinuousOpts<'a> {
    pub ifaces: &'a [String],
    pub interval_secs: u64,
    pub duration_secs: u64,
    pub csv_path: Option<&'a str>,
    pub csv_dir: Option<&'a str>,
}

#[derive(Clone, Debug)]
struct ContinuousRecord {
    time: String,
    iface: String,
    speed_mbps: f64,
}

struct ContinuousNic {
    iface: String,
    old_bytes: u64,
    old_time: Instant,
    records: Vec<(String, f64)>,
    errors: usize,
}

pub fn run_continuous(opts: &ContinuousOpts) -> Result<(), String> {
    if opts.ifaces.is_empty() {
        return Err("至少需要选择一块网卡".into());
    }
    if opts.interval_secs == 0 {
        return Err("采样间隔必须大于 0 秒".into());
    }

    let mut unique_ifaces: Vec<String> = Vec::new();
    for iface in opts.ifaces {
        let iface = iface.trim();
        if iface.is_empty() {
            return Err("网卡名不能为空".into());
        }
        if !unique_ifaces
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(iface))
        {
            unique_ifaces.push(iface.to_string());
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })
    .map_err(|e| format!("设置 Ctrl+C 处理器失败: {e}"))?;

    let clock = SystemClock;
    let t_start = clock.now();
    let mut nics = unique_ifaces
        .into_iter()
        .map(|iface| {
            let old_bytes = read_rx_bytes(&iface)?;
            Ok(ContinuousNic {
                iface,
                old_bytes,
                old_time: clock.now(),
                records: Vec::new(),
                errors: 0,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let wait = Duration::from_secs(opts.interval_secs);
    let mut records: Vec<ContinuousRecord> = Vec::new();

    let split_paths = if let Some(dir) = opts.csv_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 CSV 目录 {dir:?} 失败: {e}"))?;
        Some(interface_csv_paths(
            dir,
            &nics.iter().map(|nic| nic.iface.clone()).collect::<Vec<_>>(),
        ))
    } else {
        None
    };
    if let (Some(csv_path), Some(paths)) = (opts.csv_path, split_paths.as_ref()) {
        if paths
            .iter()
            .any(|(_, path)| std::path::Path::new(path) == std::path::Path::new(csv_path))
        {
            return Err("总 CSV 路径与某个网卡 CSV 路径相同，请改用不同路径".into());
        }
    }

    if let Some(p) = opts.csv_path {
        let header = if nics.len() == 1 {
            "\u{FEFF}Time,Speed(Mbps)\n"
        } else {
            "\u{FEFF}Time,Interface,Speed(Mbps)\n"
        };
        std::fs::write(p, header).map_err(|e| format!("创建 CSV 失败: {e}"))?;
    }
    if let Some(paths) = split_paths.as_ref() {
        for (_, path) in paths {
            std::fs::write(path, "\u{FEFF}Time,Speed(Mbps)\n")
                .map_err(|e| format!("创建网卡 CSV {path:?} 失败: {e}"))?;
        }
    }

    println!(
        "\n网卡: {}  间隔: {}s  按 Ctrl+C 停止\n",
        nics.iter()
            .map(|nic| nic.iface.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        opts.interval_secs
    );
    if nics.len() == 1 {
        println!("{:<18} {:>10}", "时间", "速率(Mbps)");
        println!("{}", "-".repeat(34));
    } else {
        println!("{:<20} {:<24} {:>12}", "时间", "网卡", "速率(Mbps)");
        println!("{}", "-".repeat(60));
    }
    let single_nic = nics.len() == 1;

    loop {
        std::thread::sleep(wait);

        if opts.duration_secs > 0
            && clock.now().saturating_duration_since(t_start).as_secs() >= opts.duration_secs
        {
            running.store(false, Ordering::SeqCst);
        }
        if !running.load(Ordering::SeqCst) {
            break;
        }

        for nic in &mut nics {
            match read_rx_bytes(&nic.iface) {
                Ok(new_bytes) => {
                    let now = clock.now();
                    let dt = now
                        .saturating_duration_since(nic.old_time)
                        .as_secs_f64()
                        .max(0.001);
                    let delta = new_bytes.saturating_sub(nic.old_bytes);
                    let mbps = delta as f64 * 8.0 / dt / 1_000_000.0;
                    let t = crate::util::now_full();
                    if single_nic {
                        println!("{:<20} {:>12.2}", t, mbps);
                    } else {
                        println!("{:<20} {:<24} {:>12.2}", t, nic.iface, mbps);
                    }
                    nic.records.push((t.clone(), mbps));
                    records.push(ContinuousRecord {
                        time: t.clone(),
                        iface: nic.iface.clone(),
                        speed_mbps: mbps,
                    });
                    if let Some(p) = opts.csv_path {
                        let mut f = std::fs::OpenOptions::new()
                            .append(true)
                            .open(p)
                            .map_err(|e| format!("打开 CSV 失败: {e}"))?;
                        if single_nic {
                            writeln!(f, "{t},{mbps:.2}")
                        } else {
                            writeln!(f, "{},{},{:.2}", csv_field(&t), csv_field(&nic.iface), mbps)
                        }
                        .map_err(|e| format!("写入 CSV 失败: {e}"))?;
                    }
                    if let Some(paths) = split_paths.as_ref() {
                        if let Some((_, path)) = paths.iter().find(|(iface, _)| iface == &nic.iface)
                        {
                            let mut f = std::fs::OpenOptions::new()
                                .append(true)
                                .open(path)
                                .map_err(|e| format!("打开网卡 CSV {path:?} 失败: {e}"))?;
                            writeln!(f, "{},{:.2}", csv_field(&t), mbps)
                                .map_err(|e| format!("写入网卡 CSV 失败: {e}"))?;
                        }
                    }
                    nic.old_bytes = new_bytes;
                    nic.old_time = now;
                }
                Err(error) => {
                    nic.errors += 1;
                    eprintln!("读取网卡 {} 数据失败: {error}", nic.iface);
                }
            }
        }
    }

    if records.is_empty() && nics.len() == 1 {
        println!("\n未捕获到数据");
        return Ok(());
    }
    if records.is_empty() {
        println!("\n没有捕获到有效数据；各网卡读取错误数见下方摘要。");
    }

    let elapsed = clock.now().saturating_duration_since(t_start).as_secs();

    println!("\n{}", "=".repeat(60));
    println!("监控时长: {elapsed}s");
    for nic in &nics {
        if nic.records.is_empty() {
            println!(
                "网卡 {}：没有有效样本，读取失败 {} 次",
                nic.iface, nic.errors
            );
            continue;
        }
        let (avg, max, min) = speed_summary(&nic.records);
        println!(
            "网卡 {}：{} 次采样，平均 {:.2} Mbps，峰值 {:.2} Mbps，最低 {:.2} Mbps，读取失败 {} 次",
            nic.iface,
            nic.records.len(),
            avg,
            max,
            min,
            nic.errors
        );
    }

    if let Some(p) = opts.csv_path {
        if nics.len() == 1 {
            let (avg, max, _) = speed_summary(&nics[0].records);
            rewrite_csv_with_header(
                p,
                &nics[0].iface,
                opts.interval_secs,
                elapsed,
                avg,
                max,
                &nics[0].records,
            )?;
        } else {
            rewrite_combined_csv(p, &nics, opts.interval_secs, elapsed, &records)?;
        }
        println!("CSV : {}", p);
    }
    if let Some(paths) = split_paths.as_ref() {
        for (nic, (_, path)) in nics.iter().zip(paths) {
            if nic.records.is_empty() {
                continue;
            }
            let (avg, max, _) = speed_summary(&nic.records);
            rewrite_csv_with_header(
                path,
                &nic.iface,
                opts.interval_secs,
                elapsed,
                avg,
                max,
                &nic.records,
            )?;
            println!("CSV [{}]: {}", nic.iface, path);
        }
    }

    Ok(())
}

fn speed_summary(records: &[(String, f64)]) -> (f64, f64, f64) {
    let mut sum = 0.0;
    let mut max = f64::NEG_INFINITY;
    let mut min = f64::INFINITY;
    for (_, speed) in records {
        sum += speed;
        max = max.max(*speed);
        min = min.min(*speed);
    }
    (sum / records.len() as f64, max, min)
}

fn rewrite_combined_csv(
    path: &str,
    nics: &[ContinuousNic],
    interval: u64,
    duration: u64,
    records: &[ContinuousRecord],
) -> Result<(), String> {
    let mut f = std::fs::File::create(path).map_err(|e| format!("重写 CSV 失败: {e}"))?;
    writeln!(f, "\u{FEFF}# === CPE NIC Monitor Report ===").map_err(|e| e.to_string())?;
    writeln!(
        f,
        "# Interfaces,{}",
        nics.iter()
            .map(|nic| csv_field(&nic.iface))
            .collect::<Vec<_>>()
            .join(";")
    )
    .map_err(|e| e.to_string())?;
    writeln!(f, "# Interval,{}s", interval).map_err(|e| e.to_string())?;
    writeln!(f, "# Duration,{}s", duration).map_err(|e| e.to_string())?;
    for nic in nics {
        if nic.records.is_empty() {
            writeln!(
                f,
                "# {},Samples,0,ReadErrors,{}",
                csv_field(&nic.iface),
                nic.errors
            )
            .map_err(|e| e.to_string())?;
        } else {
            let (avg, max, min) = speed_summary(&nic.records);
            writeln!(f, "# {},Samples,{},Average(Mbps),{:.2},Peak(Mbps),{:.2},Minimum(Mbps),{:.2},ReadErrors,{}",
                csv_field(&nic.iface), nic.records.len(), avg, max, min, nic.errors)
                .map_err(|e| e.to_string())?;
        }
    }
    writeln!(f, "# ================================").map_err(|e| e.to_string())?;
    writeln!(f, "Time,Interface,Speed(Mbps)").map_err(|e| e.to_string())?;
    for record in records {
        writeln!(
            f,
            "{},{},{:.2}",
            csv_field(&record.time),
            csv_field(&record.iface),
            record.speed_mbps
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn interface_csv_paths(dir: &str, ifaces: &[String]) -> Vec<(String, String)> {
    let mut used = std::collections::HashSet::new();
    ifaces
        .iter()
        .enumerate()
        .map(|(index, iface)| {
            let mut stem = safe_iface_filename(iface);
            let mut unique = stem.to_ascii_lowercase();
            if !used.insert(unique.clone()) {
                stem = format!("{stem}-{}", index + 1);
                unique = stem.to_ascii_lowercase();
                while !used.insert(unique.clone()) {
                    stem.push('_');
                    unique = stem.to_ascii_lowercase();
                }
            }
            (
                iface.clone(),
                std::path::Path::new(dir)
                    .join(format!("{stem}.csv"))
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .collect()
}

fn safe_iface_filename(iface: &str) -> String {
    let mut stem = iface
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    while matches!(stem.chars().last(), Some('.' | ' ')) {
        stem.pop();
    }
    if stem.is_empty() {
        stem.push_str("nic");
    }
    let reserved = ["CON", "PRN", "AUX", "NUL"];
    let upper = stem.to_ascii_uppercase();
    if reserved.contains(&upper.as_str())
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit())
    {
        stem.insert(0, '_');
    }
    stem
}

fn csv_field(value: &str) -> String {
    if value
        .chars()
        .any(|ch| matches!(ch, ',' | '"' | '\n' | '\r'))
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn rewrite_csv_with_header(
    path: &str,
    iface: &str,
    interval: u64,
    duration: u64,
    avg: f64,
    max: f64,
    records: &[(String, f64)],
) -> Result<(), String> {
    let mut f = std::fs::File::create(path).map_err(|e| format!("重写CSV失败: {e}"))?;
    writeln!(f, "\u{FEFF}# === CPE NIC Monitor Report ===").map_err(|e| format!("{e}"))?;
    writeln!(f, "# Interface,{}", csv_field(iface)).map_err(|e| format!("{e}"))?;
    writeln!(f, "# Interval,{}s", interval).map_err(|e| format!("{e}"))?;
    writeln!(f, "# Duration,{}s", duration).map_err(|e| format!("{e}"))?;
    writeln!(f, "# Average (Mbps),{:.2}", avg).map_err(|e| format!("{e}"))?;
    writeln!(f, "# Peak (Mbps),{:.2}", max).map_err(|e| format!("{e}"))?;
    writeln!(f, "# ================================").map_err(|e| format!("{e}"))?;
    writeln!(f, "Time,Speed(Mbps)").map_err(|e| format!("{e}"))?;
    for (t, s) in records {
        writeln!(f, "{},{:.2}", t, s).map_err(|e| format!("{e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 同一拍里的几路监控共用一次读数，跨拍必须重取。
    ///
    /// 共用是为了别在 macOS 上同一秒 fork 出八个 netstat（那份开销正好落在
    /// 灌包最忙的时候）；跨拍重取是正确性：拿上一拍的计数算这一拍的速率，
    /// 差值是 0，曲线上就是一条假的掉底。
    #[test]
    fn concurrent_samplers_share_one_read_but_not_across_ticks() {
        let cache: Mutex<Option<(Instant, String)>> = Mutex::new(None);
        let reads = AtomicU64::new(0);
        let fetch = || {
            reads.fetch_add(1, Ordering::SeqCst);
            format!("read-{}", reads.load(Ordering::SeqCst))
        };

        // 同一拍：八路只该真的读一次。
        for _ in 0..8 {
            assert_eq!(cached_netstat(&cache, NETSTAT_CACHE_TTL, fetch), "read-1");
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // 窗口过掉之后必须重取，不能把上一拍的计数当成这一拍的。
        assert_eq!(
            cached_netstat(&cache, Duration::from_nanos(0), fetch),
            "read-2"
        );
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    fn fake_entry(owner_id: &str, lease_secs: u64, age: Duration) -> MonEntry {
        let t0 = Instant::now() - age;
        MonEntry {
            iface: "fake0".into(),
            owner_id: owner_id.into(),
            lease_secs,
            start_rx: 1_000,
            start_tx: 2_000,
            t0,
            // 测试里 fake_entry 的年龄就是「多久没人问过」，两者取同一个时刻。
            last_touch: t0,
            errors_total: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(StopSignal::new()),
            samples: Arc::new(Mutex::new(vec![MonitorSample {
                elapsed_ms: millis_u64(age),
                interval_ms: millis_u64(age).max(1),
                rx_bytes: 1_100,
                tx_bytes: 2_200,
                rx_delta_bytes: 100,
                tx_delta_bytes: 200,
                valid: true,
                ..Default::default()
            }])),
            errors: Arc::new(Mutex::new(Vec::new())),
            handle: None,
        }
    }

    const NETSTAT: &str = r#"Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll
lo0        16384 <Link#1>                         269362     0   88650008   269362     0   88650008     0
lo0        16384 127           127.0.0.1          269362     -   88650008   269362     -   88650008     -
en0        1500  <Link#14>   aa:bb:cc:dd:ee:ff   9219567     0 9083840014  5296269     0  749169011     0
en0        1500  192.168.8     192.168.8.100     9219567     - 9083840014  5296269     -  749169011     -
"#;

    #[test]
    fn test_parse_netstat() {
        assert_eq!(parse_netstat_ib(NETSTAT, "en0").unwrap(), 9083840014);
        assert_eq!(parse_netstat_ib(NETSTAT, "lo0").unwrap(), 88650008);
        assert_eq!(
            parse_netstat_counters(NETSTAT, "en0").unwrap(),
            (9083840014, 749169011)
        );
        assert_eq!(
            parse_netstat_counters(NETSTAT, "lo0").unwrap(),
            (88650008, 88650008)
        );
        assert!(parse_netstat_ib(NETSTAT, "en9").is_err());
    }

    #[test]
    fn stop_signal_interrupts_a_long_sampling_wait() {
        let stop = Arc::new(StopSignal::new());
        let thread_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let started = Instant::now();
            let stopped = thread_stop.wait_timeout(Duration::from_secs(30));
            (stopped, started.elapsed())
        });

        ready_rx.recv().unwrap();
        stop.request_stop(Instant::now());
        let (stopped, elapsed) = handle.join().unwrap();

        assert!(stopped.is_some());
        assert!(
            elapsed < Duration::from_secs(2),
            "停止信号未及时中断等待: {elapsed:?}"
        );
    }

    #[test]
    fn stopped_monitor_records_exactly_one_final_partial_sample() {
        let stop = Arc::new(StopSignal::new());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now() - Duration::from_millis(250);
        let stopped_at = stop.request_stop(Instant::now());
        let mut reader_calls = 0;

        run_monitor_loop(
            MonitorLoopContext {
                stop,
                samples: Arc::clone(&samples),
                errors: Arc::clone(&errors),
                errors_total: Arc::new(AtomicU64::new(0)),
                wraps_at_32_bits: false,
            },
            1_000,
            2_000,
            t0,
            Duration::from_secs(30),
            &SystemClock,
            || {
                reader_calls += 1;
                Ok((1_250, 2_500))
            },
        );

        let samples = samples.lock().unwrap();
        assert_eq!(reader_calls, 1, "停止时不应先多做一次周期采样");
        assert_eq!(samples.len(), 1);
        assert!(samples[0].valid);
        assert_eq!(
            samples[0].elapsed_ms,
            millis_u64(stopped_at.duration_since(t0)),
            "终采样时间应固定在 stop 请求时刻"
        );
        assert_eq!(samples[0].rx_delta_bytes, 250);
        assert_eq!(samples[0].tx_delta_bytes, 500);
        assert!(samples[0].interval_ms >= 200);
        assert!(samples[0].interval_ms < 1_000);
        assert!(errors.lock().unwrap().is_empty());
    }

    /// 32 位计数器回绕要补一圈算进增量；复位（接口重启归零）不能被当成回绕。
    /// 64 位计数器倒退一律是复位。
    #[test]
    fn a_32_bit_counter_wrap_is_counted_but_a_reset_is_not() {
        let t0 = Instant::now();
        let state = |wraps_at_32_bits: bool, rx: u64| CounterState {
            rx,
            tx: 0,
            wraps_at_32_bits,
            baseline_at: t0,
            attempted_at: t0,
        };
        let one_second = t0 + Duration::from_secs(1);
        // 2.5G 线速一秒约 312.5 MB：跨过 2^32 之后读到一个小数。
        let before = u64::from(u32::MAX) - 100_000_000;
        let after = 212_500_000 - 100_000_001;
        let (wrapped, error) =
            record_counter_result(Ok((after, 0)), one_second, t0, &mut state(true, before));
        assert!(wrapped.valid, "{error:?}");
        assert_eq!(wrapped.rx_delta_bytes, 212_500_000);
        assert!((wrapped.rx_mbps - 1_700.0).abs() < 1e-9);

        // 复位：读数从 1 GB 掉回几 KB，补一圈要 26 Gbit/s，不可能是真流量。
        let (reset, error) = record_counter_result(
            Ok((5_000, 0)),
            one_second,
            t0,
            &mut state(true, 1_000_000_000),
        );
        assert!(!reset.valid);
        assert!(error.is_some());

        // 不会回绕的计数器（Windows / macOS / 64 位 Linux）：倒退一律是复位。
        let (unwrapped, _) =
            record_counter_result(Ok((after, 0)), one_second, t0, &mut state(false, before));
        assert!(!unwrapped.valid);

        // 读数超出 32 位范围就不是 32 位计数器，倒退只可能是复位。
        let (wide, _) = record_counter_result(
            Ok((10, 0)),
            one_second,
            t0,
            &mut state(true, u64::from(u32::MAX) + 10),
        );
        assert!(!wide.valid);
    }

    #[test]
    fn recovery_sample_uses_last_successful_counter_and_time() {
        let t0 = Instant::now();
        let mut state = CounterState {
            rx: 1_000_000,
            tx: 2_000_000,
            wraps_at_32_bits: false,
            baseline_at: t0,
            attempted_at: t0,
        };

        let (failed, error) = record_counter_result(
            Err("temporary read error".to_string()),
            t0 + Duration::from_secs(1),
            t0,
            &mut state,
        );
        assert!(!failed.valid);
        assert_eq!(failed.interval_ms, 1_000);
        assert_eq!(error.as_deref(), Some("temporary read error"));
        assert_eq!(state.rx, 1_000_000);
        assert_eq!(state.tx, 2_000_000);
        assert_eq!(state.baseline_at, t0);
        assert_eq!(state.attempted_at, t0 + Duration::from_secs(1));

        let (recovered, error) = record_counter_result(
            Ok((1_200_000, 2_100_000)),
            t0 + Duration::from_secs(2),
            t0,
            &mut state,
        );
        assert!(error.is_none());
        assert!(recovered.valid);
        assert_eq!(recovered.interval_ms, 2_000);
        assert_eq!(recovered.rx_delta_bytes, 200_000);
        assert_eq!(recovered.tx_delta_bytes, 100_000);
        assert!((recovered.rx_mbps - 0.8).abs() < 1e-12);
        assert!((recovered.tx_mbps - 0.4).abs() < 1e-12);
    }

    #[test]
    fn injected_reader_and_manual_clock_cover_failure_recovery_and_reset() {
        use crate::clock::{ManualClock, MonotonicClock};
        use crate::nic::counter::FnNicCounterReader;
        use std::collections::VecDeque;

        let clock = Arc::new(ManualClock::new());
        let stop = Arc::new(StopSignal::new());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let outcomes = Arc::new(Mutex::new(VecDeque::from([
            Err("temporary read failure".to_string()),
            Ok((1_200, 2_200)),
            Ok((900, 2_100)),
        ])));
        let calls = Arc::new(AtomicU64::new(0));
        let reader = FnNicCounterReader::new({
            let clock = Arc::clone(&clock);
            let stop = Arc::clone(&stop);
            let outcomes = Arc::clone(&outcomes);
            let calls = Arc::clone(&calls);
            move |_iface: &str| {
                clock.advance(Duration::from_secs(1));
                let result = outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted reader called too many times");
                if calls.fetch_add(1, Ordering::SeqCst) == 2 {
                    stop.request_stop(clock.now());
                }
                result
            }
        });
        let t0 = clock.now();

        run_monitor_loop(
            MonitorLoopContext {
                stop: Arc::clone(&stop),
                samples: Arc::clone(&samples),
                errors: Arc::clone(&errors),
                errors_total: Arc::new(AtomicU64::new(0)),
                wraps_at_32_bits: false,
            },
            1_000,
            2_000,
            t0,
            Duration::ZERO,
            clock.as_ref(),
            || reader.read_counters("fake0"),
        );

        let samples = samples.lock().unwrap();
        assert_eq!(samples.len(), 3);
        assert!(!samples[0].valid);
        assert_eq!(samples[0].interval_ms, 1_000);
        assert_eq!(samples[0].error, "temporary read failure");
        assert!(samples[1].valid);
        assert_eq!(samples[1].interval_ms, 2_000);
        assert_eq!(samples[1].rx_delta_bytes, 200);
        assert_eq!(samples[1].tx_delta_bytes, 200);
        assert!(!samples[2].valid, "counter reset must not become traffic");
        assert_eq!(samples[2].rx_delta_bytes, 0);
        assert_eq!(samples[2].tx_delta_bytes, 0);
        assert!(samples[2].error.contains("回退/reset"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let errors = errors.lock().unwrap();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].contains("temporary read failure"));
        assert!(errors[1].contains("回退/reset"));
    }

    #[test]
    fn monitor_manager_uses_injected_clock_and_reader() {
        use crate::clock::{ManualClock, MonotonicClock};
        use crate::nic::counter::FnNicCounterReader;
        use std::collections::VecDeque;

        let clock = Arc::new(ManualClock::new());
        let reads = Arc::new(Mutex::new(VecDeque::from([
            Ok((10_000, 20_000)),
            Ok((10_500, 20_750)),
        ])));
        let reader = Arc::new(FnNicCounterReader::new({
            let reads = Arc::clone(&reads);
            move |iface: &str| {
                assert_eq!(iface, "fake0");
                reads
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted reader called too many times")
            }
        }));
        let manager =
            MonitorMgr::with_dependencies(Arc::clone(&clock) as Arc<dyn MonotonicClock>, reader);

        let id = manager.start_owned("fake0", 5_000, "owner", 60).unwrap();
        clock.advance(Duration::from_secs(2));
        assert_eq!(manager.elapsed_ms(&id), Some(2_000));

        let output = manager.stop(&id).unwrap();
        assert!((output.seconds - 2.0).abs() < f64::EPSILON);
        assert_eq!(output.bytes, 500);
        assert_eq!(output.tx_bytes, 750);
        assert_eq!(output.samples.len(), 1);
        assert!(output.samples[0].valid);
        assert_eq!(output.samples[0].interval_ms, 2_000);
        assert!(reads.lock().unwrap().is_empty());
    }

    #[test]
    fn sweep_uses_manual_clock_without_sleeping() {
        use crate::clock::{ManualClock, MonotonicClock};
        use crate::nic::counter::FnNicCounterReader;

        let clock = Arc::new(ManualClock::new());
        let reader = Arc::new(FnNicCounterReader::new(|iface: &str| {
            assert_eq!(iface, "fake0");
            Ok((1_000, 2_000))
        }));
        let manager =
            MonitorMgr::with_dependencies(Arc::clone(&clock) as Arc<dyn MonotonicClock>, reader);
        let id = manager.start_owned("fake0", 5_000, "owner", 2).unwrap();

        // 活着与否用 resource_ids_for_owner 判，不能用 status()：status 本身
        // 就是心跳，拿它当探针会把要测的东西改掉。
        let alive = |manager: &MonitorMgr| !manager.resource_ids_for_owner("owner").is_empty();

        clock.advance(Duration::from_millis(1_999));
        manager.sweep(Duration::from_secs(60));
        assert!(alive(&manager), "还没到租约就不能被扫掉");

        clock.advance(Duration::from_millis(1));
        manager.sweep(Duration::from_secs(60));
        assert!(!alive(&manager), "从不轮询的监控仍按 lease_secs 到点回收");
        assert!(manager.status(&id).is_err());
    }

    /// 租约是心跳而不是绝对上限：还有人在问就不回收，没人问了就自己收摊。
    ///
    /// 这两条合起来才是 UI 监控能安全长跑的前提——控制台每秒来问一次，
    /// 所以租约可以配得很短；而控制台一旦被 kill，再没人来问，
    /// 一个租约周期之后 agent 自己就把它收掉了，不用等两小时。
    #[test]
    fn a_polled_monitor_keeps_its_lease_and_an_abandoned_one_expires() {
        use crate::clock::{ManualClock, MonotonicClock};
        use crate::nic::counter::FnNicCounterReader;

        let clock = Arc::new(ManualClock::new());
        let reader = Arc::new(FnNicCounterReader::new(|_: &str| Ok((1_000, 2_000))));
        let manager =
            MonitorMgr::with_dependencies(Arc::clone(&clock) as Arc<dyn MonotonicClock>, reader);
        let id = manager.start_owned("fake0", 5_000, "ui", 10).unwrap();
        let alive = |manager: &MonitorMgr| !manager.resource_ids_for_owner("ui").is_empty();

        // 每 6 秒问一次，问 5 轮——总时长 30 秒，远超 10 秒的租约。
        for round in 0..5 {
            clock.advance(Duration::from_secs(6));
            assert!(
                manager.status(&id).is_ok(),
                "第 {round} 轮：还在轮询的监控不该被扫掉"
            );
            manager.sweep(Duration::from_secs(60));
            assert!(alive(&manager), "第 {round} 轮：心跳必须续上租约");
        }

        // 页面没了，不再有人来问。
        clock.advance(Duration::from_secs(9));
        manager.sweep(Duration::from_secs(60));
        assert!(alive(&manager), "还没超过租约，不能提前回收");

        clock.advance(Duration::from_secs(1));
        manager.sweep(Duration::from_secs(60));
        assert!(!alive(&manager), "没人再问，一个租约周期后必须自行回收");
    }

    /// 网卡消失时每一拍都会推一条错误；正文要裁掉，计数不能丢。
    #[test]
    fn a_flood_of_identical_errors_is_trimmed_but_still_counted() {
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_total = Arc::new(AtomicU64::new(0));
        let context = MonitorLoopContext {
            stop: Arc::new(StopSignal::new()),
            samples: Arc::new(Mutex::new(Vec::new())),
            errors: Arc::clone(&errors),
            errors_total: Arc::clone(&errors_total),
            wraps_at_32_bits: false,
        };
        let pushes = MONITOR_MAX_KEPT_ERRORS + 500;
        for i in 0..pushes {
            context.errors_total.fetch_add(1, Ordering::SeqCst);
            let mut kept = context.errors.lock().unwrap();
            kept.push(format!("读取失败 #{i}"));
            while kept.len() > MONITOR_MAX_KEPT_ERRORS {
                kept.remove(0);
            }
        }

        let kept = errors.lock().unwrap();
        assert_eq!(kept.len(), MONITOR_MAX_KEPT_ERRORS, "正文必须封顶");
        assert_eq!(
            kept.last().map(String::as_str),
            Some(format!("读取失败 #{}", pushes - 1).as_str()),
            "留下的必须是最近的那批，不是最早的"
        );
        assert_eq!(
            errors_total.load(Ordering::SeqCst) as usize,
            pushes,
            "裁掉正文不能把计数也裁掉"
        );
    }

    #[test]
    fn stop_owner_stops_only_matching_entries_and_returns_each_result() {
        let mgr = MonitorMgr::new();
        {
            let mut g = mgr.inner.lock().unwrap();
            g.insert(
                "mon-owner-a-2".into(),
                fake_entry("owner-a", 60, Duration::from_secs(2)),
            );
            g.insert(
                "mon-owner-b".into(),
                fake_entry("owner-b", 60, Duration::from_secs(2)),
            );
            g.insert(
                "mon-owner-a-1".into(),
                fake_entry("owner-a", 60, Duration::from_secs(2)),
            );
        }

        assert_eq!(
            mgr.resource_ids_for_owner("owner-a"),
            vec!["mon-owner-a-1", "mon-owner-a-2"]
        );
        let stopped = mgr.stop_owner("owner-a");
        assert!(mgr.resource_ids_for_owner("owner-a").is_empty());
        assert_eq!(mgr.resource_ids_for_owner("owner-b"), vec!["mon-owner-b"]);
        assert_eq!(
            stopped
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["mon-owner-a-1", "mon-owner-a-2"]
        );
        assert!(stopped.iter().all(|(_, result)| result.is_ok()));

        let g = mgr.inner.lock().unwrap();
        assert_eq!(g.len(), 1);
        assert!(g.contains_key("mon-owner-b"));
    }

    #[test]
    fn sweep_uses_entry_lease_and_legacy_fallback_independently() {
        let mgr = MonitorMgr::new();
        {
            let mut g = mgr.inner.lock().unwrap();
            g.insert(
                "dynamic-expired".into(),
                fake_entry("dynamic", 1, Duration::from_secs(2)),
            );
            g.insert(
                "dynamic-live".into(),
                fake_entry("dynamic", 60, Duration::from_secs(2)),
            );
            g.insert(
                "legacy-live".into(),
                fake_entry("", 0, Duration::from_secs(2)),
            );
            g.insert(
                "legacy-expired".into(),
                fake_entry("", 0, Duration::from_secs(20)),
            );
        }

        mgr.sweep(Duration::from_secs(10));

        let g = mgr.inner.lock().unwrap();
        assert!(!g.contains_key("dynamic-expired"));
        assert!(g.contains_key("dynamic-live"));
        assert!(g.contains_key("legacy-live"));
        assert!(!g.contains_key("legacy-expired"));
    }

    #[test]
    fn monitor_rejects_unrepresentable_dynamic_lease_before_touching_interface() {
        let mgr = MonitorMgr::new();
        let error = mgr
            .start_owned("interface-must-not-be-read", 1_000, "owner", u64::MAX)
            .unwrap_err();
        assert!(error.contains("lease_secs"));
        assert!(error.contains("过大"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_counter_reader_rejects_path_like_interface_names() {
        for iface in ["../etc", "/proc", "a\\b", "..", ""] {
            assert!(
                !super::linux_iface_component(iface),
                "{iface:?} must not be a sysfs path component"
            );
        }
        assert!(super::linux_iface_component("eth0"));
        assert!(super::read_counters("../etc")
            .unwrap_err()
            .contains("安全的路径组件"));
    }

    #[test]
    fn status_returns_latest_sample_without_stopping_monitor() {
        let mgr = MonitorMgr::new();
        {
            let mut g = mgr.inner.lock().unwrap();
            g.insert(
                "mon-live".into(),
                fake_entry("owner-live", 60, Duration::from_secs(2)),
            );
        }

        let status = mgr.status("mon-live").unwrap();
        assert_eq!(status.id, "mon-live");
        assert_eq!(status.iface, "fake0");
        assert_eq!(status.sample_count, 1);
        let latest = status.latest_sample.unwrap();
        assert!(latest.valid);
        assert_eq!(latest.rx_delta_bytes, 100);
        assert_eq!(latest.tx_delta_bytes, 200);
        assert!(mgr.inner.lock().unwrap().contains_key("mon-live"));

        assert!(mgr.status("missing-monitor").is_err());
    }

    #[test]
    fn monitor_csv_fields_escape_commas_quotes_and_newlines() {
        assert_eq!(super::csv_field("eth0"), "eth0");
        assert_eq!(super::csv_field("USB, Ethernet"), "\"USB, Ethernet\"");
        assert_eq!(super::csv_field("Wi\"Fi"), "\"Wi\"\"Fi\"");
    }

    #[test]
    fn per_interface_csv_filenames_are_safe_and_collision_free() {
        let ifaces = vec![
            "Ethernet/USB".to_string(),
            "Ethernet:USB".to_string(),
            "CON".to_string(),
        ];
        let paths = super::interface_csv_paths("monitor_logs", &ifaces);
        let expected = |name: &str| {
            std::path::Path::new("monitor_logs")
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(paths[0].1, expected("Ethernet_USB.csv"));
        assert_ne!(
            paths[0].1.to_ascii_lowercase(),
            paths[1].1.to_ascii_lowercase()
        );
        assert_eq!(paths[2].1, expected("_CON.csv"));
    }

    #[test]
    fn multi_interface_rate_summary_is_per_interface() {
        let records = vec![
            ("t1".to_string(), 10.0),
            ("t2".to_string(), 30.0),
            ("t3".to_string(), 20.0),
        ];
        assert_eq!(super::speed_summary(&records), (20.0, 30.0, 10.0));
    }
}
