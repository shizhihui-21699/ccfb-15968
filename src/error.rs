//! 跨 FFI 边界返回的状态码。
//!
//! 设计原则：
//! - 只用 `i32` 这种 C ABI 明确规定布局的标量，绝不跨边界传 `Result`、枚举或引用；
//! - `0` 表示成功，负值表示失败，C 宿主可直接 `if (rc < 0)` 判断；
//! - 恐慌被边界捕获后统一映射为 [`MFP_ERR_PANICKED`]，绝不把 `Box<dyn Any>` 带出边界；
//! - 保留分段，便于宿主按类别做统计和告警，而不是只能看到一个 -1。

/// 成功。
pub const MFP_OK: i32 = 0;

/// 通用错误：未细分的内部失败。
pub const MFP_ERR_INTERNAL: i32 = -1;
/// 入参非法（空指针、越界长度等）。
pub const MFP_ERR_INVALID_ARG: i32 = -2;
/// 会话不存在或已被销毁。
pub const MFP_ERR_NO_SESSION: i32 = -3;
/// 码流包畸形，解析失败。属于数据面的正常拒绝路径，不是进程级故障。
pub const MFP_ERR_MALFORMED: i32 = -4;
/// 输出缓冲区不足。
pub const MFP_ERR_BUFFER_TOO_SMALL: i32 = -5;
/// 边界捕获到了 Rust 恐慌，已转为该错误码。宿主必须把本次调用视作失败。
pub const MFP_ERR_PANICKED: i32 = -6;
/// 插件（全局或该会话）已被标记为中毒，拒绝继续服务，等待宿主处置。
pub const MFP_ERR_POISONED: i32 = -7;

/// 把状态码翻译成静态字符串，供宿主打日志。返回 `'static` 字符串，
/// 宿主不需要也不允许释放。
#[no_mangle]
pub extern "C" fn mfp_status_str(code: i32) -> *const std::os::raw::c_char {
    let s: &[u8] = match code {
        MFP_OK => b"ok\0",
        MFP_ERR_INTERNAL => b"internal error\0",
        MFP_ERR_INVALID_ARG => b"invalid argument\0",
        MFP_ERR_NO_SESSION => b"no such session\0",
        MFP_ERR_MALFORMED => b"malformed packet\0",
        MFP_ERR_BUFFER_TOO_SMALL => b"output buffer too small\0",
        MFP_ERR_PANICKED => b"rust panic caught at ffi boundary\0",
        MFP_ERR_POISONED => b"plugin state poisoned\0",
        _ => b"unknown status\0",
    };
    s.as_ptr() as *const std::os::raw::c_char
}
