//! C ABI 导出层。
//!
//! 接口分两类，对应需求中“区分需要跨语言展开的接口”：
//!
//! 1. 普通接口：`#[no_mangle] pub extern "C" fn`，内部一律经
//!    [`crate::boundary::guard`] / [`crate::boundary::guard_session`] 收口，
//!    恐慌绝不越过边界，宿主只看到错误码。这是默认、也是唯一推荐的形态。
//! 2. 展开接口：`#[no_mangle] pub extern "C-unwind" fn`（Rust 1.81 起 ABI 稳定），
//!    仅用于宿主运行时本身支持展开、且业务明确要求致命恐慌继续传播的场景。
//!    即便如此，内部仍先 catch 一次，只对白名单致命恐慌放行。
//!
//! 所有函数开头都做指针校验；所有 `unsafe` 块都标注安全契约所依赖的前提。

use std::ffi::c_char;
use std::os::raw::c_int;

use crate::boundary::{as_mut_slice, as_slice, guard, should_resume};
use crate::error::{MFP_ERR_INVALID_ARG, MFP_ERR_NO_SESSION, MFP_ERR_PANICKED, MFP_OK};
use crate::panic_hook::{self, PanicRecordC};
use crate::process;
use crate::state;

/// 插件初始化：安装零分配恐慌钩子。幂等，宿主应在加载后首先调用；
/// 漏调也不会失效——其他导出会惰性安装。
#[no_mangle]
pub extern "C" fn mfp_init() -> c_int {
    guard(|| {
        panic_hook::install();
        MFP_OK
    }) as c_int
}

/// 创建会话，返回会话 id；返回 0 表示失败（有效 id 从 1 开始）。
#[no_mangle]
pub extern "C" fn mfp_session_create() -> u64 {
    // 创建路径不返回 i32 状态码，用 0 表达失败；内部仍包 guard 防恐慌。
    guard(|| state::create_session() as i32) as u64
}

/// 销毁会话。返回 0 成功，负值为错误码。
#[no_mangle]
pub extern "C" fn mfp_session_destroy(session_id: u64) -> c_int {
    guard(|| {
        if state::destroy_session(session_id) {
            MFP_OK
        } else {
            MFP_ERR_NO_SESSION
        }
    }) as c_int
}

/// 处理一个码流包（普通接口，恐慌在边界转错误码）。
///
/// # Safety
/// 宿主契约：
/// - `input` 指向 `input_len` 字节的合法只读内存，调用期间有效；
/// - `out` 指向 `out_cap` 字节的合法可写内存，且与 `input` 不重叠；
/// - `written` 为空时允许传 NULL，非空时指向一个可写的 `uintptr_t`。
#[no_mangle]
pub unsafe extern "C" fn mfp_process(
    session_id: u64,
    input: *const u8,
    input_len: usize,
    out: *mut u8,
    out_cap: usize,
    written: *mut usize,
) -> c_int {
    // SAFETY: 切片有效性依赖上面的宿主契约；转换后立刻进入安全 Rust。
    unsafe {
        let in_slice = match as_slice(input, input_len) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let out_slice = match as_mut_slice(out, out_cap) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let mut local_written = 0usize;
        let code = process::process(session_id, in_slice, out_slice, &mut local_written);
        if !written.is_null() {
            // SAFETY: 契约保证 written 非空时指向可写的 usize。
            written.write(local_written);
        }
        code as c_int
    }
}

/// 查询会话健康状态。返回 0 健康，`MFP_ERR_POISONED` 表示已隔离。
#[no_mangle]
pub extern "C" fn mfp_session_health(session_id: u64) -> c_int {
    guard(|| process::check_session_health(session_id)) as c_int
}

/// 显式恢复被隔离的会话；完整性检查不过则维持隔离并返回错误码。
#[no_mangle]
pub extern "C" fn mfp_session_recover(session_id: u64) -> c_int {
    guard(|| process::recover_session(session_id)) as c_int
}

/// 读取最近的恐慌记录（C 侧结构体数组），返回写入条数；负值为错误码。
///
/// # Safety
/// `out` 非空时须指向至少 `cap` 个 `mfp_panic_record` 的可写数组。
#[no_mangle]
pub unsafe extern "C" fn mfp_panic_records(
    out: *mut PanicRecordC,
    cap: usize,
) -> c_int {
    unsafe {
        guard(|| {
            if out.is_null() || cap == 0 {
                return MFP_ERR_INVALID_ARG;
            }
            // SAFETY: 宿主契约保证容量与可写性。
            let buf = std::slice::from_raw_parts_mut(out, cap);
            panic_hook::read_records(buf) as i32
        }) as c_int
    }
}

/// 清空恐慌环形缓冲（累计计数保留）。
#[no_mangle]
pub extern "C" fn mfp_panic_records_clear() -> c_int {
    guard(|| {
        panic_hook::clear_records();
        MFP_OK
    }) as c_int
}

/// 进程内累计恐慌次数，供监控系统轮询。
#[no_mangle]
pub extern "C" fn mfp_panic_count() -> u64 {
    panic_hook::panic_count()
}

/// 故障注入配置（仅 fault-injection 构建存在）。
#[cfg(feature = "fault-injection")]
#[no_mangle]
pub extern "C" fn mfp_debug_inject_after(after: u64) -> c_int {
    guard(|| {
        crate::parser::configure_injection(after);
        MFP_OK
    }) as c_int
}

/// 故障注入版处理入口（仅 fault-injection 构建存在），
/// 用于在演练环境验证“遗留裸索引恐慌”也能被边界吞掉。
///
/// # Safety
/// 同 [`mfp_process`]。
#[cfg(feature = "fault-injection")]
#[no_mangle]
pub unsafe extern "C" fn mfp_debug_process_unguarded(
    session_id: u64,
    input: *const u8,
    input_len: usize,
    out: *mut u8,
    out_cap: usize,
    written: *mut usize,
) -> c_int {
    unsafe {
        let in_slice = match as_slice(input, input_len) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let out_slice = match as_mut_slice(out, out_cap) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let mut local_written = 0usize;
        let code = process::process_legacy_unguarded(
            session_id,
            in_slice,
            out_slice,
            &mut local_written,
        );
        if !written.is_null() {
            written.write(local_written);
        }
        code as c_int
    }
}

// ---------------------------------------------------------------------------
// 跨语言展开接口（extern "C-unwind"）——受控样例
// ---------------------------------------------------------------------------

/// 与普通 [`mfp_process`] 功能相同，但 ABI 允许恐慌合法地跨边界展开。
///
/// 适用前提：宿主是支持展开的运行时（如带异常的 C++），且双方工具链、
/// 展开表、对象格式一致。纯 C 宿主**不要**链接这个符号。
///
/// 即便允许展开，这里仍先 catch：默认策略 [`should_resume`] 对所有恐慌
/// 返回 false，即行为与普通接口一致；只有显式白名单的致命恐慌才会被
/// `resume_unwind` 放行，杜绝畸形包恐慌直接穿透。
///
/// # Safety
/// 同 [`mfp_process`]。
#[no_mangle]
pub unsafe extern "C-unwind" fn mfp_process_unwind(
    session_id: u64,
    input: *const u8,
    input_len: usize,
    out: *mut u8,
    out_cap: usize,
    written: *mut usize,
) -> c_int {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    unsafe {
        let in_slice = match as_slice(input, input_len) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let out_slice = match as_mut_slice(out, out_cap) {
            Ok(s) => s,
            Err(code) => return code as c_int,
        };
        let mut local_written = 0usize;

        panic_hook::install();
        let result = catch_unwind(AssertUnwindSafe(|| {
            process::process(session_id, in_slice, out_slice, &mut local_written)
        }));
        match result {
            Ok(code) => {
                if !written.is_null() {
                    written.write(local_written);
                }
                code as c_int
            }
            Err(payload) => {
                if should_resume(payload.as_ref()) {
                    // 白名单致命恐慌：在 C-unwind ABI 下合法展开给宿主。
                    crate::boundary::resume_if_fatal(payload);
                }
                MFP_ERR_PANICKED as c_int
            }
        }
    }
}

/// 仅供头文件生成参考：C 侧 `char*` 入参目前没有使用，保留类型绑定避免悬空导入。
#[allow(dead_code)]
fn _c_char_anchor(_: *const c_char) {}
