//! 插件内部状态：会话注册表、中毒标志与完整性检查。
//!
//! # 恐慌为什么会把状态“改一半”
//! Rust 的恐慌按栈展开，会丢弃当前栈帧里的局部变量，但对已经写入 `Mutex`
//! 保护的共享状态没有事务回滚能力：一个函数可能刚更新完 `packets_in`，
//! 还没更新 `packets_ok` 就越界恐慌了，留下违反内部不变量的状态。
//!
//! # 本工程的两条防线
//! 1. 结构性防线：解析在锁外、只动栈上局部变量；持锁区只做短事务提交，
//!    且提交逻辑本身不允许恐慌（见 `process`）。恐慌发生时共享状态通常还没被碰。
//! 2. 检测性防线：每次边界捕获恐慌后调用 [`SessionState::verify_integrity`]，
//!    显式核对不变量；失败则把会话（必要时整个插件）标记中毒，停止服务，
//!    而不是带着半残状态继续处理后续正常码流。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};

/// 单个会议会话的可变处理状态。
pub struct SessionState {
    /// 宿主侧会话 id，仅用于日志关联，状态机本身不依赖它。
    pub id: u64,
    /// 进入处理的包总数。
    pub packets_in: u64,
    /// 完整走完处理流水线的包数。
    pub packets_ok: u64,
    /// 被判定为畸形而拒绝的包数（拒绝是正常数据面行为，不算故障）。
    pub packets_malformed: u64,
    /// 本会话上被边界接住的恐慌次数。
    pub panics_caught: u64,
    /// 会话级中毒：一旦置位，该会话的所有后续调用直接返回 `MFP_ERR_POISONED`。
    poisoned: AtomicBool,
}

impl SessionState {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            packets_in: 0,
            packets_ok: 0,
            packets_malformed: 0,
            panics_caught: 0,
            poisoned: AtomicBool::new(false),
        }
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    pub fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    /// 显式清除会话中毒位。仅在调用方已确认状态可修复（例如通过
    /// [`SessionState::verify_integrity`]）后使用，恢复流程见 `process::recover_session`。
    pub fn clear_poison(&self) {
        self.poisoned.store(false, Ordering::Release);
    }

    /// 完整性检查：核对所有计数器不变量。返回 `false` 意味着状态已经
    /// 无法自洽，调用方必须把会话标记中毒并停止对它服务。
    ///
    /// 不变量：
    /// - 所有计数器单调非负（u64 天然保证，这里不重复检查）；
    /// - `ok + malformed <= in`（in 计数先于一切分支递增）；
    /// - `panics_caught <= in`（恐慌只可能在处理已计入 in 的包时发生）。
    pub fn verify_integrity(&self) -> bool {
        let accounted = self.packets_ok.checked_add(self.packets_malformed);
        let ok_le_in = match accounted {
            Some(v) => v <= self.packets_in,
            None => false, // 计数器溢出本身就是完整性失败
        };
        ok_le_in && self.panics_caught <= self.packets_in
    }
}

/// 进程级插件中毒：会话无关的全局不变量被破坏时置位（例如注册表本身异常）。
static GLOBAL_POISONED: AtomicBool = AtomicBool::new(false);

/// 会话注册表。`RwLock` 只保护 HashMap 结构；具体会话的状态由各自的
/// [`SessionState`] + 内部原子量/Mutex 保护，避免全局大锁串住数据面。
/// HashMap::new 不是 const fn，静态表用 LazyLock 延迟初始化（无每包分配）。
static SESSIONS: LazyLock<RwLock<HashMap<u64, Mutex<SessionState>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// 自增会话句柄，只在创建/销毁路径使用，不在每包热路径上分配。
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn global_poisoned() -> bool {
    GLOBAL_POISONED.load(Ordering::Acquire)
}

pub fn poison_global() {
    GLOBAL_POISONED.store(true, Ordering::Release);
}

/// 仅供测试与显式恢复接口使用：清除全局中毒位。
pub fn clear_global_poison() {
    GLOBAL_POISONED.store(false, Ordering::Release);
}

/// 创建会话，返回宿主侧句柄 id。
pub fn create_session() -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut table = SESSIONS.write().expect("session table poisoned");
    table.insert(id, Mutex::new(SessionState::new(id)));
    id
}

/// 销毁会话。返回 false 表示句柄不存在。
pub fn destroy_session(id: u64) -> bool {
    let mut table = SESSIONS.write().expect("session table poisoned");
    table.remove(&id).is_some()
}

/// 在会话上执行一个短事务。
///
/// 闭包收到 `&mut SessionState`，持有的是会话级 `Mutex`。
/// 注意：
/// - 闭包**不得**做解析等可能恐慌的重活——解析应在调用本函数之前、锁外完成；
/// - 闭包内只允许算术和字段写入，保证“持锁区不可恐慌”，从源头消除半更新；
/// - 若闭包仍然恐慌（防御性假设），Rust 会让该 `Mutex` 中毒，
///   下一次 `lock()` 返回 [`std::sync::PoisonError`]，这里把它翻译成全局中毒。
pub fn with_session<R>(id: u64, f: impl FnOnce(&mut SessionState) -> R) -> Result<R, i32> {
    use crate::error::{MFP_ERR_NO_SESSION, MFP_ERR_POISONED};

    if global_poisoned() {
        return Err(MFP_ERR_POISONED);
    }

    // 读锁只覆盖 HashMap 查表，立刻释放。
    let guard = SESSIONS.read().map_err(|_| {
        poison_global();
        MFP_ERR_POISONED
    })?;
    let session_mutex = guard.get(&id).ok_or(MFP_ERR_NO_SESSION)?;

    // 会话级 Mutex：中毒说明上一次持锁期间发生了展开，状态不可信。
    let mut session = match session_mutex.lock() {
        Ok(g) => g,
        Err(_) => {
            poison_global();
            return Err(MFP_ERR_POISONED);
        }
    };

    if session.is_poisoned() {
        return Err(MFP_ERR_POISONED);
    }

    Ok(f(&mut session))
}

/// 恐慌恢复路径专用：对会话做完整性检查并按需中毒。
/// 返回该会话当前是否仍然健康。
pub fn quarantine_if_broken(id: u64) -> bool {
    let Ok(guard) = SESSIONS.read() else {
        poison_global();
        return false;
    };
    let Some(session_mutex) = guard.get(&id) else {
        return false;
    };
    let Ok(session) = session_mutex.lock() else {
        poison_global();
        return false;
    };
    if session.verify_integrity() {
        true
    } else {
        session.poison();
        false
    }
}

/// 管理通道：在已确认完整性可接受后清除会话中毒位。
///
/// 与数据面的 [`with_session`] 不同，这条路径**故意绕过中毒快速失败**，
/// 否则中毒状态将无法被清除。它只应由显式恢复接口
/// （`process::recover_session` / `mfp_session_recover`）调用，
/// 且调用前必须先通过完整性检查；返回 false 表示会话不存在或锁中毒。
pub fn admin_clear_session_poison(id: u64) -> bool {
    let Ok(guard) = SESSIONS.read() else {
        poison_global();
        return false;
    };
    let Some(session_mutex) = guard.get(&id) else {
        return false;
    };
    let Ok(session) = session_mutex.lock() else {
        poison_global();
        return false;
    };
    session.clear_poison();
    true
}

/// 当前存活会话数（测试 / 可观测性用）。
pub fn session_count() -> usize {
    SESSIONS.read().map(|t| t.len()).unwrap_or(0)
}
