//! 主线程看门狗：主线程停摆时由独立线程落一条 `error` 日志（停摆自证）。
//!
//! 触发面（2026-09-28 实测）：主线程点击栅栏图标后卡进 Windows 输入法/TSF
//! （imm32 ↔ MSCTF）的同步等待——事件循环、4s 心跳日志、托盘/热键一并失效，
//! 日志直接断流，假死在日志里没有任何痕迹。本模块让停摆可自证：
//!
//! - 进消息循环前武装一个**单次触发**的可等待定时器（相对时间，`STALL_MS` 后到期）。
//!   定时器全程只有一个，由 [`heartbeat`] 反复续期——**不是**周期定时器；
//! - 主线程每派发一个 UI 事件就调 [`heartbeat`] 刷新时间戳并续期定时器——**不新增
//!   周期唤醒**：空闲期唯一的事件源就是既有的 4s `SyncLibrary` 心跳，约束 10 的
//!   `QueryThreadCycleTime` 判据不变；
//! - 主线程停摆 ⇒ 定时器到期 ⇒ 看门狗线程核对心跳时间戳后写 `error` 日志
//!   （tracing 的 appender 是独立线程，主线程停摆不影响落盘），随后**重新武装同一个
//!   定时器继续观察**——停摆不结束就持续告警，且停摆越久报告越稀（见
//!   [`report_interval`]）。日志带 `phase` 字段（收尾阶段名，见 `main.rs` 的
//!   `ExitPhase`）——退出收尾滞留时直接点名卡点；
//! - 同一次停摆的**首次报告**写完日志后立刻抓一份线程转储（plan 11 的 d2）：卡死时
//!   人工抓取往往赶不上窗口，自动抓取让「为什么卡」有据可查。只在首次报告抓取
//!   （`REPORT_SINCE_MS` 0→now 的那次跃迁，进程已经停摆 ≥30s，栈状态可代表故障
//!   现场；持续停摆后续抓取只多占磁盘）。顺序是「先日志、后 dump」：dbghelp 会挂起
//!   进程内其它线程，若恰好挂住持有堆锁的线程，抓取本身可能跟着阻塞——但至少第一条
//!   error 已经进入日志通道（落盘由 appender 线程抢在挂起前刷出，见“已知上限”）；
//! - 主线程恢复 ⇒ 由 [`heartbeat`] 落一条 `warn`（带实测停摆时长）并清除报告态。
//!
//! **为什么告警必须是持续的**（2026-10-17 事件教训）：当天进程无响应被终止，日志断流
//! 到事件记录只有 **28.4 秒**，差 1.6 秒没够 30 秒阈值——原「落一条就退出线程」的一次性
//! 语义下，这行 `error` 永远不会落，取证窗口整个丢失。持续告警把「停摆多久」变成可
//! 观测量：任意时长的停摆都至少留下一行。
//!
//! **为什么「恢复」只能由主线程自证**：定时器由 [`heartbeat`] 续期，主线程一旦恢复，
//! 心跳会把到期时刻不断推后——定时器再也不会到期，看门狗线程再也醒不过来。所以恢复
//! 判定只能挂在 [`heartbeat`]：能走到那里本身就是「事件回路已复活」的充分证据。
//!
//! **已知上限**：若主线程停摆时恰好持有进程堆锁，看门狗线程的日志格式化分配也可能
//! 阻塞——本机制覆盖「等事件/等系统调用」型停摆，覆盖不了「持堆锁死锁」型。持续告警
//! **不放大**该风险：一旦阻塞，一次也落不下来，与报告次数无关。
//! 不做自动恢复：Win32 同步调用无法安全中断，要恢复只能重启进程。
//!
//! **转储的边界**：停摆转储只保留 dataDir 下 `dumps/` 里最近 3 份（防反复卡死撑爆盘），
//! 单份大小取决于进程内存（本进程数十 MB 级）。转储只在**首次报告**抓取一次（进程
//! 已停摆 ≥30s 足够代表故障现场，持续停摆后续抓取只浪费磁盘）；每次停摆（经过恢复）
//! 都是一次新的首次报告，允许再抓一份。抓取写入走 `.tmp` 临时名、成功后才
//! `rename` 成正式文件，半成品不冒充正式转储；`.tmp` 残留同样有界（下次抓取先清、
//! 本次失败即删，见 [`write_hang_dump_to`]）。`MiniDumpWriteDump` 的导入是静态链接
//! （`dbghelp.dll` 随进程一起被加载器映射），但它在首次调用时会**动态加载
//! `dbgcore.dll`**——在 `spawn` 阶段预加载后者（见 [`preload_dump_deps`]），避免抓取
//! 时才走加载器锁（正是 plan 12/13 记录过的收尾停滞点）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::Debug::{
    MiniDumpWithDataSegs, MiniDumpWithFullMemoryInfo, MiniDumpWithHandleData,
    MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithProcessThreadData, MiniDumpWithThreadInfo,
    MiniDumpWithUnloadedModules, MiniDumpWriteDump,
};
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, GetCurrentProcess, GetCurrentProcessId, SetWaitableTimer,
    WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
    SYNCHRONIZATION_SYNCHRONIZE, TIMER_MODIFY_STATE,
};

/// 主线程心跳（进程内单调毫秒）。**只由主线程写**、看门狗只读。
/// 0 = 尚未收到第一个心跳，此时停摆时长按 `START_MS`（spawn 时刻）起算。
static MAIN_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);

/// 看门狗定时器句柄的原始值（`HANDLE` 非 `Sync`，跨线程只传数值）。
/// 只在 `spawn` 创建一次，进程生命周期内一直持有（有意不回收）。
static WATCHDOG_TIMER: AtomicU64 = AtomicU64::new(0);

/// `spawn` 时刻（单调毫秒）：首个心跳到来前的停摆起算点。
static START_MS: AtomicU64 = AtomicU64::new(0);

/// 单调时钟基准：`Instant` 不受 NTP 授时/手改系统时间的跳变影响（墙钟会误判停摆）。
static MONO_BASE: OnceLock<Instant> = OnceLock::new();

/// 续期失败告警只发一次。
static ARM_WARNED: AtomicBool = AtomicBool::new(false);

/// 转储目录（`<data_dir>/dumps`）：由 [`spawn`] 在看门狗线程启动前写入后只读，
/// 看门狗线程读它拼转储路径。`spawn` 未跑（测试/老调用点）时为空 ⇒ 不抓转储。
static DUMP_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

/// 停摆阈值：心跳 4s ⇒ 30s = 连续缺 7 个心跳（正常负载下不可能）。
///
/// **不得低于 15s**：plan 12 的退出收尾兜底（T1=15s 落 warn、T2=45s 强制结束）把本
/// 阈值当作取证窗口的起点（见 `docs/plans/11-hang-resilience-and-ime-scope.md` §7）。
const STALL_MS: u64 = 30_000;

/// 长停摆门槛：停摆超过 5 分钟后，报告间隔从 [`STALL_MS`] 放宽到本值（见
/// [`report_interval`]）。永久假死不需要每 30 秒刷一行——「卡死了多久」由日志首末
/// 行的时间戳与 `stalled_ms` 字段读出，密集重复不增加信息量。
const LONG_STALL_MS: u64 = 300_000;

/// `dumps/` 保留上限：只留最近 N 份停摆转储（防反复卡死撑爆磁盘）。plan 11 §2.1 定的 3 份。
const DUMP_KEEP: usize = 3;

/// 首次报告时刻（进程内单调毫秒）；0 = 当前没有未恢复的停摆报告。
///
/// 写入者两端、语义不对称（对照旁路数据对齐律）：
/// - 看门狗：`compare_exchange(0 → now)` —— **只有首次生效**，后续报告沿用同一时刻，
///   于是「报告了几次」与「首次报告距今多久」是两个独立观测量。这个跃迁同时是
///   **转储门控的唯一真源**：只有跃迁成功的那次报告抓转储（见 `watch()`）；
/// - 主线程：[`heartbeat`] 用 `swap(0)` 清除（恢复自证）。
///
/// 竞态最坏后果：看门狗在清除之后立刻置位 ⇒ 主线程下一拍多落一条恢复行（诊断量，
/// 无害）；看门狗把「清除后重新置位」误判为新停摆的首次报告而多抓一份转储，靠
/// `stalled_ms` 复核挡住（已恢复则远小于阈值）。门控只认这一次跃迁，不认
/// `REPORT_SEQ`——后者与本变量分属两个原子，旧实现按 `seq == 1` 门控时，清零与
/// `fetch_add` 的撕裂会残留 `seq=1/SINCE=0` 死状态，让下一次真停摆漏抓（审查 #1）。
static REPORT_SINCE_MS: AtomicU64 = AtomicU64::new(0);

/// **本次停摆**里已落了几条 `error`（第 1 条 = 刚越过阈值）。
///
/// 看门狗单调递增；主线程在恢复自证时清零（[`heartbeat`]）。跨线程竞态的最坏后果是
/// 序号重复或跳号——**纯诊断量，不参与任何判定**（转储门控走 `REPORT_SINCE_MS`
/// 的跃迁，不走这里）。
static REPORT_SEQ: AtomicU64 = AtomicU64::new(0);

/// env 覆盖的阈值上限（毫秒）：`arm()` 里 `ms * 10_000` 要塞进 i64，超过约
/// 9.2e14 ms 就溢出（debug panic / release 翻负成绝对时刻立即触发）。取 1 小时封顶
/// 足够覆盖一切验证场景，远离溢出边界。
const STALL_MS_MAX: u64 = 3_600_000;

/// env 覆盖阈值的**纯解析**（见 [`stall_threshold_ms`]）：合法带 ≥500 且 ≤[`STALL_MS_MAX`]，
/// 其余（未设/不可解析/越界）一律回落编译期 [`STALL_MS`]。纯函数，可单测，不读真实环境。
fn parse_stall_threshold(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 500 && *v <= STALL_MS_MAX)
        .unwrap_or(STALL_MS)
}

/// 实际生效的停摆阈值：首次读取时求值并缓存（`OnceLock`），此后零开销——
/// `heartbeat()` 在每次 UI 事件都在调它，不能每次都查环境变量（`GetEnvironmentVariableW`
/// + 字符串分配）。
///
/// `WINBOSK_STALL_MS`（毫秒，500..=[`STALL_MS_MAX`]）覆盖编译期 [`STALL_MS`]，
/// 仅供自动化验证注入短停摆（manual 矩阵 #4）；正式运行不设 env，行为不变。
fn stall_threshold_ms() -> u64 {
    static CACHED: OnceLock<u64> = OnceLock::new();
    *CACHED.get_or_init(|| parse_stall_threshold(std::env::var("WINBOSK_STALL_MS").ok().as_deref()))
}

/// 报告间隔（毫秒）：停摆越久报告越稀。纯函数，可单测。
fn report_interval(stalled_ms: u64) -> u64 {
    report_interval_with(stalled_ms, stall_threshold_ms(), LONG_STALL_MS)
}

/// 报告间隔（毫秒）：停摆越久报告越稀。纯函数，可单测。阈值参数化便于注入验证。
fn report_interval_with(stalled_ms: u64, stall_ms: u64, long_stall_ms: u64) -> u64 {
    if stalled_ms < long_stall_ms {
        stall_ms
    } else {
        long_stall_ms
    }
}

fn now_mono_ms() -> u64 {
    MONO_BASE.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// 停摆时长（毫秒）：距最后一次心跳的间隔；从未有过心跳时按 `start` 起算。
fn stall_age_ms(now: u64, last_heartbeat: u64, start: u64) -> u64 {
    now.saturating_sub(if last_heartbeat == 0 {
        start
    } else {
        last_heartbeat
    })
}

/// 恢复日志用的停摆时长（毫秒）：**从不停摆判定里那套「首个心跳前按 spawn 起算」的
/// 口径退化**——[`heartbeat`] 拿到的 `prev` 为 0 意味着本进程从未有过心跳，此时
/// 「距上次心跳的间隔」无从谈起，报 0 而不是把启动期耗时说成一次停摆。
fn recovery_stall_ms(now: u64, prev_heartbeat: u64) -> u64 {
    if prev_heartbeat == 0 {
        0
    } else {
        now.saturating_sub(prev_heartbeat)
    }
}

/// 创建可等待定时器（优先 `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`，失败退化为普通
/// 可等待定时器；两者都不成才返回 `None`）。与 `winbosk-render` 动画时钟同款 API。
fn create_timer() -> Option<HANDLE> {
    // 最小权限：只需改状态 + 等待，不要 TIMER_ALL_ACCESS。
    let rights = (TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0;
    let h = unsafe {
        CreateWaitableTimerExW(
            None,
            PCWSTR::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            rights,
        )
        .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, rights))
        .unwrap_or_default()
    };
    (!h.is_invalid()).then_some(h)
}

/// 以相对时间武装/续期定时器：`due` 为负 = 相对时间（单位 100ns），`lPeriod = 0`
/// ⇒ 单次触发、不自动重排。重新武装同时把已触发的信号复位（手动复位定时器语义）。
fn arm(timer: HANDLE, ms: u64) -> bool {
    let due: i64 = -((ms as i64) * 10_000);
    unsafe { SetWaitableTimer(timer, &due, 0, None, None, false).is_ok() }
}

/// 续期/重新武装；失败会持续发生（逐次告警会刷屏），只告警一次。
fn rearm(timer: HANDLE) -> bool {
    if arm(timer, stall_threshold_ms()) {
        return true;
    }
    if !ARM_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("看门狗定时器续期失败：主线程停摆将无日志自证");
    }
    false
}

/// 启动看门狗：创建定时器并起一个线程等它到期。返回后调用方无需持有任何句柄。
///
/// 在**进消息循环前**调用：启动期的重活（图标提取 / Shell 右键菜单预热）不计入
/// 停摆判定——否则冷启动偶发的慢初始化会误报。
///
/// `dump_dir` 是停摆转储的落点（`<data_dir>/dumps`）：spawn 时一并建目录并预热
/// 转储依赖（见 [`preload_dump_deps`]），并清理上次运行遗留的 `.tmp` 半成品
/// （见 [`prune_stale_tmps`]），保证 `dumps/` 从启动起就是有界的。建目录失败只影响
/// 转储、不影响看门狗本身（日志照常落）——`dumps/` 不可写时 [`write_hang_dump`] 直接跳过。
pub(crate) fn spawn(dump_dir: &std::path::Path) {
    START_MS.store(now_mono_ms(), Ordering::Relaxed);
    // 转储目录在建线程前就绪：看门狗线程之后只读它拼路径。建目录失败不在这里
    // 报警（会和真正的启动错误混在一起）；抓取时写不进去会在 error 日志里点名。
    let _ = std::fs::create_dir_all(dump_dir);
    prune_stale_tmps(dump_dir);
    preload_dump_deps();
    let _ = DUMP_DIR.set(dump_dir.to_path_buf());
    let Some(timer) = create_timer() else {
        tracing::warn!("看门狗定时器创建失败：主线程停摆将无日志自证");
        return;
    };
    if !arm(timer, stall_threshold_ms()) {
        tracing::warn!("看门狗定时器武装失败：主线程停摆将无日志自证");
        return;
    }
    // `HANDLE` 内部是裸指针、非 `Send`：跨线程只传原始数值，在闭包内重建。
    let raw = timer.0 as u64;
    WATCHDOG_TIMER.store(raw, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("winbosk-watchdog".into())
        .spawn(move || watch(HANDLE(raw as *mut core::ffi::c_void)));
    if spawned.is_err() {
        tracing::warn!("看门狗线程创建失败：主线程停摆将无日志自证");
    }
}

/// 主线程每派发一个 UI 事件调用（含模态菜单期间的嵌套派发）：刷新心跳时间戳并把
/// 定时器续期到 `STALL_MS` 之后。挂在既有事件回路上，不建自己的周期源。
///
/// 若此前看门狗报告过停摆（[`REPORT_SINCE_MS`] 非 0），这里同时落一条**恢复**日志并
/// 清除报告态——能走到本函数即证明事件回路已复活。停摆时长由 `prev`（本次刷新前的
/// 心跳时刻）实测得出，不读看门狗写的时间戳，避免跨线程时钟解释歧义。
pub(crate) fn heartbeat() {
    let now = now_mono_ms();
    let prev = MAIN_HEARTBEAT_MS.swap(now, Ordering::Relaxed);
    let reported_at = REPORT_SINCE_MS.swap(0, Ordering::Relaxed);
    if reported_at != 0 {
        // 恢复自证：报告态非空 ⇒ 主线程刚刚从一次已报告的停摆里回来。
        // `prev == 0` 只可能出现在「从未有过心跳就先被报告」的边界，此时按 0 记
        // （启动期耗时不是停摆，见 [`recovery_stall_ms`]）。
        let stalled_ms = recovery_stall_ms(now, prev);
        REPORT_SEQ.store(0, Ordering::Relaxed); // 本次停摆结束，序号归零。
        tracing::warn!(
            stalled_ms,
            stalled_s = stalled_ms / 1000,
            reported_ms_ago = now.saturating_sub(reported_at),
            "主线程已从停摆中恢复：事件回路重新可用（停摆时长为实测值；若反复发生请按日志抓取转储）"
        );
    }
    let timer = HANDLE(WATCHDOG_TIMER.load(Ordering::Relaxed) as *mut core::ffi::c_void);
    if !timer.is_invalid() {
        let _ = rearm(timer);
    }
}

/// 看门狗线程：定时器到期后核对心跳——两次采样都确认停摆才落 `error` 日志，随后
/// **重新武装同一定时器继续观察**（持续告警；停摆不结束就一直报，间隔见
/// [`report_interval`]）。
///
/// 两次采样复核的理由（沿用原一次性版本）：系统休眠/唤醒的瞬间、或长同步操作刚收尾
/// 时，心跳可能还陈旧而主线程已经复活——隔 1.5s 再采样，两次都停摆才判定（不把
/// 「睡醒」误报成卡死）。误报的代价已从「白烧掉取证窗口」降为「多几行日志」，但
/// 宁可多复核一次仍然成立。
fn watch(timer: HANDLE) {
    loop {
        let rc = unsafe { WaitForSingleObject(timer, INFINITE) };
        if rc.0 != WAIT_OBJECT_0.0 {
            // 等待失败（句柄异常等）：静默退出，绝不能带着坏句柄空转。
            return;
        }
        if !stalled() {
            // 到期与续期竞态（心跳刚落地、定时器未及重置）：重新武装继续观察。
            if !rearm(timer) {
                return;
            }
            continue;
        }
        // 二次采样复核：系统休眠/唤醒的瞬间、或长同步操作刚收尾时，心跳可能还陈旧而
        // 主线程已经复活——隔 1.5s 再采样，两次都停摆才判定（不把「睡醒」误报成卡死）。
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        if !stalled() {
            if !rearm(timer) {
                return;
            }
            continue;
        }
        let last = MAIN_HEARTBEAT_MS.load(Ordering::Relaxed);
        let now = now_mono_ms();
        let stalled_ms = stall_age_ms(now, last, START_MS.load(Ordering::Relaxed));
        if stalled_ms < stall_threshold_ms() {
            // 二次采样与置位之间主线程刚好恢复：这一拍不是停摆，不记报告、更不抓转储
            // （旧实现直落 error + 按 seq 误抓 0ms 转储，见审查 #1）。
            if !rearm(timer) {
                return;
            }
            continue;
        }
        // 只置位一次：后续报告沿用同一时刻，「报告了几次」与「首次报告距今多久」
        // 于是成为两个独立观测量。跃迁成功（`first_report`）同时是转储门控的唯一
        // 真源——不认 `REPORT_SEQ`（双原子撕裂会残留死状态让下次真停摆漏抓）。
        let first_report = REPORT_SINCE_MS
            .compare_exchange(0, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        let seq = REPORT_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::error!(
            stalled_ms,
            stalled_s = stalled_ms / 1000,
            last_heartbeat_ms = last,
            report_seq = seq,
            // 收尾阶段名（`ExitPhase` 写入；空串 = 不在收尾期）。仅诊断用，
            // 不参与停摆判定口径——退出收尾滞留时它直接点名卡点。
            phase = crate::current_phase(),
            "主线程停摆：≥{}s 未回到事件循环（疑似卡死在同步调用，或正在执行长同步 I/O；进程仍存活，可用任务管理器右键该进程「创建转储文件」取证）",
            stalled_ms / 1000
        );
        // 首次报告立刻抓一份转储（plan 11 d2）：进程已停摆 ≥30s，这一刻的栈足够
        // 代表故障现场；持续停摆再抓只占磁盘。门控认 `first_report`（REPORT_SINCE_MS
        // 的跃迁）而非 `seq == 1`——双原子在清除/递增之间撕裂会残留死状态。
        // **顺序是「先日志、后 dump」**：dbghelp 会挂起进程内其它线程（包括日志
        // appender 的写盘线程），若恰好挂住持有堆锁的线程，抓取本身可能跟着阻塞、
        // 后续报告也随之停摆——这是自进程转储的固有限制，不夸大保证：至少第一条
        // error 已进入通道，appender 有机会在挂起前刷出。抓取同步做在看门狗线程里。
        if first_report {
            write_hang_dump(stalled_ms);
        }
        // 持续观察：重新武装同一定时器。间隔随停摆时长放宽——永久假死不需要每 30s
        // 刷一行，首末行时间戳已给出时长。
        if !arm(timer, report_interval(stalled_ms)) {
            // 武装失败：退化为默认间隔再试一次（`rearm` 内只告警一次，不刷屏）；
            // 仍失败说明句柄已失效，退出而非带着坏句柄空转。
            if !rearm(timer) {
                return;
            }
        }
    }
}

/// 采样判定：距最后一次心跳的间隔是否已达生效阈值（[`stall_threshold_ms`]）。
fn stalled() -> bool {
    let last = MAIN_HEARTBEAT_MS.load(Ordering::Relaxed);
    stall_age_ms(now_mono_ms(), last, START_MS.load(Ordering::Relaxed)) >= stall_threshold_ms()
}

/// 预热转储依赖：在 `spawn` 时主动加载，避免首次抓转储时才走加载器锁
/// （收尾期新建线程的同类陷阱见 plan 12/13）。要预热的两个 DLL 角色不同：
/// - `dbghelp.dll` 是 `MiniDumpWriteDump` 的静态 IAT 导入，随进程启动就被映射，
///   这里再 `LoadLibrary` 只是加引用计数——留着它只为缺它时在 spawn 期就 warn
///   出来，而不是等真的卡死时才发现两者都不可用；
/// - `dbgcore.dll` 是 `MiniDumpWriteDump` 首次调用时才动态加载的真依赖，预热它
///   才真的把加载器锁挡在故障时刻之外。
///
/// 句柄**有意泄漏不释放**（`LoadLibrary` 返回的 `HMODULE` 只加引用计数、不 `FreeLibrary`）——
/// 进程存活期它一直得在，释放了反而可能在抓取瞬间被卸载。加载失败只落一条 warn。
fn preload_dump_deps() {
    for name in ["dbgcore.dll", "dbghelp.dll"] {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        if let Err(e) = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
            tracing::warn!("{name} 预加载失败，停摆转储可能不可用: {e}");
        }
    }
}

/// 停摆转储类型（plan 11 §2.1 实测口径 `0x1965`）
///
/// 数据段 + 句柄数据 + 已卸载模块 + 间接引用内存 + 线程数据 + 完整内存信息 +
/// 线程信息。实测本进程一份约 34 MB，只为定位「卡在哪个同步调用」，不需要全内存转储。
fn hang_dump_type() -> windows::Win32::System::Diagnostics::Debug::MINIDUMP_TYPE {
    use windows::Win32::System::Diagnostics::Debug::MINIDUMP_TYPE;
    MINIDUMP_TYPE(
        MiniDumpWithDataSegs.0
            | MiniDumpWithHandleData.0
            | MiniDumpWithUnloadedModules.0
            | MiniDumpWithIndirectlyReferencedMemory.0
            | MiniDumpWithProcessThreadData.0
            | MiniDumpWithFullMemoryInfo.0
            | MiniDumpWithThreadInfo.0,
    )
}

/// 写一份本进程的停摆转储到 `dir`，随后清理旧转储只留最近 [`DUMP_KEEP`] 份。
///
/// 只在看门狗线程的**首次报告**里调用（见 `watch()`，经 [`DUMP_DIR`] 取默认目录；
/// 测试直接传临时目录，不碰全局 [`DUMP_DIR`]）。写入走 `.tmp` 临时名，成功后才
/// `rename` 成正式 `hang-*.dmp`——写入途中被强杀的半成品不会冒充正式转储、
/// 也不会占着保留名额；`.tmp` 残留一并有界（抓取先清、失败即删，见正文与
/// [`prune_stale_tmps`]）。所有失败只落日志、绝不让看门狗线程退出：转储写不出
/// 不该连带丢掉后面的「停摆持续多久」报告。
///
/// `dir` 不可建/不可写时静默跳过（日志已说明停摆事实，取证降级为日志）。
fn write_hang_dump(stalled_ms: u64) {
    let Some(dir) = DUMP_DIR.get() else {
        // spawn 没给目录（测试路径）：无处落盘，静默跳过。日志已说明停摆事实。
        return;
    };
    write_hang_dump_to(dir, stalled_ms);
}

/// [`write_hang_dump`] 的可测正文：目录显式传入，测试不碰全局 [`DUMP_DIR`]。
fn write_hang_dump_to(dir: &std::path::Path, stalled_ms: u64) {
    let _ = std::fs::create_dir_all(dir);
    // 先清上次运行遗留的 .tmp 半成品（强杀在 rename 前留下来的）：新写之前把它们
    // 全数删掉——单实例互斥保证没有别的本进程实例正在写，不会误伤在写的转储。
    prune_stale_tmps(dir);
    let pid = unsafe { GetCurrentProcessId() };
    // 同秒内反复停摆靠 pid+停摆毫秒数避免撞名；真撞名时 create_new 失败走日志下次再来。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let final_path = dir.join(format!("hang-{stamp}-pid{pid}-{stalled_ms}ms.dmp"));
    // 先写 .tmp 成功后再 rename：半成品不冒充正式转储（审查 #6）。
    let tmp_path = final_path.with_extension("dmp.tmp");
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
    {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(dump = %final_path.display(), "停摆转储创建失败: {e}");
            return;
        }
    };
    use std::os::windows::io::AsRawHandle;
    let handle = HANDLE(file.as_raw_handle());
    let result = unsafe {
        MiniDumpWriteDump(
            GetCurrentProcess(),
            pid,
            handle,
            hang_dump_type(),
            None,
            None,
            None,
        )
    };
    // 先释放文件句柄再查大小/清理：另一进程的杀软扫描不该把我们刚写的转储锁住。
    drop(file);
    match result {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
                let _ = std::fs::remove_file(&tmp_path);
                let _ = std::fs::remove_file(&final_path);
                tracing::error!(dump = %final_path.display(), "停摆转储落盘失败: {e}");
                return;
            }
            let size = std::fs::metadata(&final_path)
                .map(|m| m.len())
                .unwrap_or_default();
            tracing::error!(
                dump = %final_path.display(),
                dump_bytes = size,
                "停摆转储已写入（主线程调用栈见转储内 ThreadList）"
            );
            prune_dumps(dir, DUMP_KEEP);
        }
        Err(e) => {
            // 半成品不留：写失败的转储对取证无价值，还占着最近一份的保留名额。
            let _ = std::fs::remove_file(&tmp_path);
            tracing::error!(dump = %final_path.display(), "停摆转储写入失败: {e}");
        }
    }
}

/// 清理 `dumps/` 里遗留的 `.tmp` 半成品（写入途中被强杀、在 `rename` 成正式
/// `hang-*.dmp` 之前留下来的碎片）。`.tmp` 没有取证价值、又占字节：不删就会无声积压，
/// 所以它和正式转储一样必须有界。调用点只有两处且都安全：
/// - [`spawn`]（启动期）：上一个进程已死，遗留 `.tmp` 必是死碎片；
/// - [`write_hang_dump_to`] 开头（新抓取前）：单实例互斥保证没有别的本进程实例
///   正在写，本次自己的 `.tmp` 还在清扫之后才创建，不会误删。
///
/// 只认本模块写出的临时名（`hang-*.dmp.tmp`），手放的其它文件不动。删除失败忽略
/// （下次启动/抓取再试），目录不可读时直接返回。
fn prune_stale_tmps(dir: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let is_tmp = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("hang-") && n.ends_with(".dmp.tmp"));
        if is_tmp {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// `dumps/` 只留最近 `keep` 份 `hang-*.dmp`，删最旧的。文件名带 unix 秒时间戳，
/// 名字序即时间序；同秒的以停摆毫秒数兜底排序（字符串序足够，不精确但无害）。
/// 删除失败忽略（下次抓取再试），目录不可读时直接返回。
fn prune_dumps(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dumps: Vec<std::path::PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("hang-") && n.ends_with(".dmp"))
        })
        .collect();
    if dumps.len() <= keep {
        return;
    }
    dumps.sort();
    for old in &dumps[..dumps.len() - keep] {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WAIT_TIMEOUT;

    /// 停摆时长口径：首个心跳前按 spawn 起算；有过心跳后按心跳起算；时钟回退不为负。
    #[test]
    fn stall_age_uses_spawn_until_first_heartbeat() {
        assert_eq!(stall_age_ms(31_000, 0, 1_000), 30_000);
        assert_eq!(stall_age_ms(5_000, 4_000, 0), 1_000);
        assert_eq!(stall_age_ms(3_000, 4_000, 0), 0);
    }

    /// 恢复时长口径：`prev == 0`（从未有过心跳）时报 0，而不是把启动期耗时说成停摆。
    #[test]
    fn recovery_stall_ms_does_not_report_startup_as_stall() {
        assert_eq!(recovery_stall_ms(10_000, 4_000), 6_000);
        assert_eq!(recovery_stall_ms(10_000, 0), 0);
        assert_eq!(recovery_stall_ms(3_000, 4_000), 0); // 时钟回退不为负
    }

    /// 报告间隔阶梯：短停摆按 `STALL_MS`，长停摆放宽到 `LONG_STALL_MS`。
    #[test]
    fn report_interval_escalates_for_long_stalls() {
        assert_eq!(report_interval_with(0, STALL_MS, LONG_STALL_MS), STALL_MS);
        assert_eq!(
            report_interval_with(STALL_MS, STALL_MS, LONG_STALL_MS),
            STALL_MS
        );
        assert_eq!(
            report_interval_with(LONG_STALL_MS - 1, STALL_MS, LONG_STALL_MS),
            STALL_MS
        );
        assert_eq!(
            report_interval_with(LONG_STALL_MS, STALL_MS, LONG_STALL_MS),
            LONG_STALL_MS
        );
        assert_eq!(
            report_interval_with(u64::MAX, STALL_MS, LONG_STALL_MS),
            LONG_STALL_MS
        );
    }

    /// 注入阈值解析口径（纯函数，不读真实环境变量）：未设/不可解析/越界一律回落
    /// 编译期 30s，合法带直通。
    #[test]
    fn parse_stall_threshold_bounds() {
        assert_eq!(parse_stall_threshold(None), STALL_MS);
        assert_eq!(parse_stall_threshold(Some("")), STALL_MS);
        assert_eq!(parse_stall_threshold(Some("abc")), STALL_MS);
        assert_eq!(parse_stall_threshold(Some("499")), STALL_MS);
        assert_eq!(parse_stall_threshold(Some("500")), 500);
        assert_eq!(parse_stall_threshold(Some(" 1500 ")), 1500);
        assert_eq!(parse_stall_threshold(Some("3600000")), 3_600_000);
        assert_eq!(parse_stall_threshold(Some("3600001")), STALL_MS);
        assert_eq!(
            parse_stall_threshold(Some("99999999999999999999")),
            STALL_MS
        );
    }

    /// 相对时间武装 → 到期触发；再次武装把已触发的信号复位（手动复位语义）。
    /// 顺带验证「相对时间单次触发」这条零周期唤醒的地基。
    #[test]
    fn timer_fires_after_relative_due_and_rearms() {
        let Some(t) = create_timer() else {
            return; // 环境不支持可等待定时器：跳过（正式运行会 warn）
        };
        assert!(arm(t, 30));
        let rc = unsafe { WaitForSingleObject(t, 5_000) };
        assert_eq!(rc.0, WAIT_OBJECT_0.0);
        assert!(arm(t, 60_000));
        let rc = unsafe { WaitForSingleObject(t, 0) };
        assert_eq!(rc.0, WAIT_TIMEOUT.0);
    }

    /// 转储类型即 plan 11 实测口径 0x1965（防止日后误改成全内存/裸 Normal 而无人发觉）。
    #[test]
    fn hang_dump_type_matches_plan11_probe() {
        assert_eq!(hang_dump_type().0, 0x1965);
    }

    /// 停摆转储真写一遍（不依赖主线程卡死）：本测试进程自己给自己抓一份，
    /// 验证 MiniDumpWriteDump 在当前构建里可用。写到临时目录并校验 MDMP 魔数
    /// （转储文件首 4 字节），验完删除全目录。走 `write_hang_dump_to` 显式目录，
    /// 不碰全局 `DUMP_DIR`（避免 OnceLock 污染其它测试）。
    /// 目录名带测试专属后缀：测试默认并行跑，绝不能与别的转储测试共用同一目录
    /// （曾因只用 pid 命名、两个 `write_hang_dump_to` 测试互删对方文件而偶发失败）。
    #[test]
    fn write_hang_dump_writes_valid_minidump() {
        let dir =
            std::env::temp_dir().join(format!("winbosk-dump-test-{}-valid", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dump dir");

        write_hang_dump_to(&dir, 30_000);

        let mut found = None;
        for entry in std::fs::read_dir(&dir).expect("read dump dir").flatten() {
            let p = entry.path();
            if p.extension().map(|e| e == "dmp").unwrap_or(false) {
                found = Some(p);
                break;
            }
        }
        let path = found.expect("dump file written");
        let bytes = std::fs::read(&path).expect("read dump");
        assert!(bytes.len() > 1024, "dump too small: {} bytes", bytes.len());
        assert_eq!(&bytes[..4], b"MDMP", "minidump magic");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 保留策略：超过上限时删最旧的，只留最近 `keep` 份；非 `hang-*.dmp` 文件不动。
    #[test]
    fn prune_dumps_keeps_newest_only() {
        let dir =
            std::env::temp_dir().join(format!("winbosk-prune-test-{}-dumps", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create prune dir");
        for name in [
            "hang-1-pid1-30000ms.dmp",
            "hang-2-pid1-30000ms.dmp",
            "hang-3-pid1-30000ms.dmp",
            "hang-4-pid1-30000ms.dmp",
            "hang-5-pid1-30000ms.dmp",
            "other.txt",
        ] {
            std::fs::write(dir.join(name), b"x").expect("seed file");
        }
        prune_dumps(&dir, 3);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read prune dir")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "hang-3-pid1-30000ms.dmp".to_string(),
                "hang-4-pid1-30000ms.dmp".to_string(),
                "hang-5-pid1-30000ms.dmp".to_string(),
                "other.txt".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.tmp` 半成品清理：只删 `hang-*.dmp.tmp`，正式转储与其它文件不动。
    #[test]
    fn prune_stale_tmps_removes_only_hang_tmps() {
        let dir =
            std::env::temp_dir().join(format!("winbosk-tmp-test-{}-prune", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create tmp test dir");
        for name in [
            "hang-1-pid1-30000ms.dmp.tmp",
            "hang-2-pid1-30000ms.dmp.tmp",
            "hang-1-pid1-30000ms.dmp",
            "other.txt",
        ] {
            std::fs::write(dir.join(name), b"x").expect("seed file");
        }
        prune_stale_tmps(&dir);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read tmp test dir")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "hang-1-pid1-30000ms.dmp".to_string(),
                "other.txt".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 抓取前先清旧 `.tmp`：预置的遗留半成品在 `write_hang_dump_to` 后必须消失，
    /// 且本次正式转储正常落盘。不断言目录总数（测试并行时同目录还可能有迟到的
    /// 其它清理动作），只断言「遗留 `.tmp` 已消失 + 本次转储存在」这一对语义。
    /// 目录名带测试专属后缀，绝不与其它用例共用目录（并行互删曾致偶发失败）。
    #[test]
    fn write_hang_dump_clears_stale_tmps_first() {
        let dir = std::env::temp_dir().join(format!(
            "winbosk-dump-tmp-test-{}-clears",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dump tmp dir");
        std::fs::write(dir.join("hang-1-pid1-30000ms.dmp.tmp"), b"stale").expect("seed stale tmp");

        write_hang_dump_to(&dir, 30_000);

        let names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dump tmp dir")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert!(
            !names.iter().any(|n| n == "hang-1-pid1-30000ms.dmp.tmp"),
            "stale .tmp survived write: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with(".dmp")),
            "expected the new dump to exist: {names:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
