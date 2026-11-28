//! FFI 边界：所有跨语言调用的唯一恐慌收口。
//!
//! # 为什么必须在边界 catch_unwind
//! Rust 的恐慌展开依赖 Rust 自己的展开表和 landing pad。一旦展开进入 C 帧，
//! C 没有对应的展开语义，属于未定义行为；新版 rustc 对此直接 abort 整个进程，
//! 这正是线上几百场会议同时中断的机理。因此规则只有一条：
//! **任何 `extern "C"` 导出都不允许把恐慌带出 Rust 侧。**
//!
//! # UnwindSafe 的含义
//! [`std::panic::catch_unwind`] 要求闭包是 `UnwindSafe`，而 `&mut` 可变引用默认
//! 不满足——编译器在提醒：展开可能让被引用的状态停在半更新点。这里用
//! [`std::panic::AssertUnwindSafe`] 明确接管这个责任，但**不是无视它**：
//! 会话版包装在捕获恐慌后强制执行完整性检查（见 `state::quarantine_if_broken`），
//! 把“可能不安全”变成“检查过才继续服务”。
//!
//! # 热路径开销
//! 无恐慌时 `catch_unwind` 只是一次多返回目标的调用约定封装，在开启优化的
//! 构建里接近零成本（集成测试中有基准对照）。完整性检查、锁、日志都只在
//! 真正发生恐慌的冷路径执行，正常码流不付这笔钱。

use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::error::{MFP_ERR_INTERNAL, MFP_ERR_PANICKED, MFP_ERR_POISONED};
use crate::panic_hook;
use crate::state;

/// 无会话上下文的导出用包装：捕获恐慌，转成错误码。
pub fn guard<F>(f: F) -> i32
where
    F: FnOnce() -> i32,
{
    panic_hook::install();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_payload) => {
            // payload 已在 panic hook 里零分配落盘/落环形缓冲，这里不再触碰它，
            // 避免在恢复路径上引入任何分配或再次恐慌的可能。
            MFP_ERR_PANICKED
        }
    }
}

/// 带会话上下文的导出用包装。
///
/// 捕获恐慌后：
/// 1. 对该会话做完整性检查，不变量被破坏则隔离会话（中毒），后续调用快速失败；
/// 2. 若会话级检查发现注册表级异常（Mutex 中毒等），升级为全局中毒；
/// 3. 记录该会话的恐慌计数，供宿主侧可观测性读取。
pub fn guard_session<F>(session_id: u64, f: F) -> i32
where
    F: FnOnce() -> Result<i32, i32>,
{
    panic_hook::install();
    let outcome = catch_unwind(AssertUnwindSafe(f));
    match outcome {
        Ok(Ok(code)) => code,
        Ok(Err(code)) => code,
        Err(_payload) => {
            // 冷路径：先计数，再做完整性检查。计数写在短事务里，本身不恐慌。
            let _ = state::with_session(session_id, |s| s.panics_caught += 1);
            let healthy = state::quarantine_if_broken(session_id);
            if healthy {
                MFP_ERR_PANICKED
            } else {
                // 状态已不可信，明确告知宿主该会话被隔离，而不是含糊地报内部错误。
                MFP_ERR_POISONED
            }
        }
    }
}

/// 指针入参校验：非空且长度可覆盖。通过则返回借用切片，失败返回错误码。
///
/// # Safety
/// 调用方（C 宿主）必须保证 `ptr..ptr+len` 在调用期间指向合法的、
/// 不会被并发释放的内存。这是 C ABI 侧的契约，Rust 侧无法凭空证明，
/// 只能在契约成立的前提下把裸指针转成切片。
pub unsafe fn as_slice<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], i32> {
    if ptr.is_null() {
        return Err(MFP_ERR_INVALID_ARG);
    }
    if len == 0 {
        return Ok(&[]);
    }
    // SAFETY: 契约如上；len 非零时才构造切片。
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// 可变版本，逻辑同 [`as_slice`]。
///
/// # Safety
/// 同 [`as_slice`]，且宿主需保证该内存可写、无别名写者。
pub unsafe fn as_mut_slice<'a>(ptr: *mut u8, len: usize) -> Result<&'a mut [u8], i32> {
    if ptr.is_null() {
        return Err(MFP_ERR_INVALID_ARG);
    }
    if len == 0 {
        return Ok(&mut []);
    }
    // SAFETY: 契约如上。
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

use crate::error::MFP_ERR_INVALID_ARG;

/// 需要跨语言展开的接口专用 ABI 标记（Rust 1.81+ 稳定）。
///
/// 绝大多数导出应使用普通 `extern "C"` + `guard`，恐慌在 Rust 侧被吞掉转错误码。
/// 只有宿主本身也是支持展开的运行时（如 C++ 且双方工具链约定一致）、
/// 且业务上**需要**让 Rust 恐慌继续向外传播时，才允许用 `extern "C-unwind"`。
/// 本工程给出一个受控样例 `mfp_process_unwind`：即便声明为 C-unwind，
/// 仍先做一次 catch_unwind，只把显式选择放行的恐慌类型重新展开，
/// 防止任意畸形包恐慌直接砸进宿主。
pub fn resume_if_fatal(payload: Box<dyn std::any::Any + Send>) -> ! {
    // 走到这里说明业务判定该恐慌属于“进程无法继续”的致命类，
    // 由 C-unwind ABI 合法地把展开带出边界，而不是 UB。
    std::panic::resume_unwind(payload)
}

/// 仅供 `extern "C-unwind"` 样例使用：判断捕获到的恐慌是否应放行。
/// 当前策略：全部吞掉转错误码（最保守）。需要放行致命类时在此处白名单化，
/// 例如识别特定的 marker 类型后调用 [`resume_if_fatal`]。
pub fn should_resume(_payload: &(dyn std::any::Any + Send)) -> bool {
    false
}

/// 内部错误的统一兜底，避免在导出层散落魔法数字。
pub fn internal_error() -> i32 {
    MFP_ERR_INTERNAL
}
