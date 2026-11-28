//! 码流处理流水线：把“解析 / 改写”与“状态提交”严格分阶段。
//!
//! 阶段划分是本工程保证状态一致性的结构性手段：
//! 1. **锁外解析**：所有可能因畸形输入而失败/恐慌的逻辑都在会话锁之外，
//!    只操作入参切片和栈上局部变量，恐慌时共享状态原封不动；
//! 2. **锁内短事务**：解析成功后才拿会话锁，闭包内只有整数运算和字段写入，
//!    属于“不可恐慌区”，要么完整提交、要么不进入。

use crate::boundary;
use crate::error::{MFP_ERR_INVALID_ARG, MFP_ERR_POISONED, MFP_OK};
#[cfg(feature = "fault-injection")]
use crate::error::MFP_ERR_MALFORMED;
use crate::parser;
use crate::state;

/// 处理一个码流包的 Rust 侧实现，返回给 FFI 层的状态码。
///
/// - `input`：宿主收到的原始包（只读借用，插件不释放）；
/// - `out` / `out_len`：宿主提供的输出缓冲，改写结果写入其中；
/// - `written`：成功时回填实际写入字节数。
pub fn process(
    session_id: u64,
    input: &[u8],
    out: &mut [u8],
    written: &mut usize,
) -> i32 {
    boundary::guard_session(session_id, || {
        // ---- 阶段 1：锁外解析。畸形包在这里以 Err 返回，不碰共享状态 ----
        let pkt = match parser::parse_packet(input) {
            Ok(p) => p,
            Err(code) => {
                // 拒绝路径也要记账，但记账本身放进短事务，保证计数器一致。
                state::with_session(session_id, |s| {
                    s.packets_in += 1;
                    s.packets_malformed += 1;
                })?;
                return Ok(code);
            }
        };

        // 同样在锁外做改写，输出缓冲不足属于可预期错误。
        let n = match parser::rewrite_packet(&pkt, out) {
            Ok(n) => n,
            Err(code) => return Ok(code),
        };

        // ---- 阶段 2：锁内短事务。只有算术和字段写，不允许失败/恐慌 ----
        state::with_session(session_id, |s| {
            s.packets_in += 1;
            s.packets_ok += 1;
            *written = n;
            Ok(MFP_OK)
        })?
    })
}

/// 故障注入版处理：走重构前“无防护”的解析路径，用于证明边界包装
/// 能把遗留代码里的越界恐慌变成错误码而不是进程 abort。
#[cfg(feature = "fault-injection")]
pub fn process_legacy_unguarded(
    session_id: u64,
    input: &[u8],
    out: &mut [u8],
    written: &mut usize,
) -> i32 {
    boundary::guard_session(session_id, || {
        if input.len() < parser::HEADER_LEN {
            return Ok(MFP_ERR_MALFORMED);
        }
        // legacy_parse_unguarded 内部的裸索引可能恐慌——由 guard_session 兜底。
        let pkt = parser::legacy_parse_unguarded(input);
        let n = parser::rewrite_packet(&pkt, out)?;
        state::with_session(session_id, |s| {
            s.packets_in += 1;
            s.packets_ok += 1;
            *written = n;
            Ok(MFP_OK)
        })?
    })
}

/// 会话健康检查的 Rust 侧实现，供导出层和测试复用。
pub fn check_session_health(session_id: u64) -> i32 {
    if state::global_poisoned() {
        return MFP_ERR_POISONED;
    }
    match state::with_session(session_id, |s| s.is_poisoned()) {
        Ok(true) => MFP_ERR_POISONED,
        Ok(false) => MFP_OK,
        Err(code) => code,
    }
}

/// 显式恢复：清除会话中毒位前重新做完整性检查，检查不过则维持隔离。
pub fn recover_session(session_id: u64) -> i32 {
    // 先在不触碰中毒快速失败逻辑的前提下复核不变量。
    if !state::quarantine_if_broken(session_id) {
        return MFP_ERR_INVALID_ARG;
    }
    if state::admin_clear_session_poison(session_id) {
        MFP_OK
    } else {
        MFP_ERR_INVALID_ARG
    }
}
