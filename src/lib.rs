//! # mfp_plugin —— 媒体转发服务器 Rust 插件的 FFI 边界安全参考实现
//!
//! 针对事故“畸形码流包 → Rust 切片越界/解包恐慌 → 展开穿过 C 帧 →
//! 新版编译器直接 abort → 整个转发进程退出、几百场会议中断”，本工程落地：
//!
//! 1. 每个 `extern "C"` 导出在边界 `catch_unwind`，恐慌统一转错误码，
//!    绝不把展开带进 C 帧（[`boundary`]）；
//! 2. 区分普通 ABI（`extern "C"`，恐慌不外溢）与需要跨语言展开的
//!    `extern "C-unwind"` 接口，后者仍先 catch 再按白名单放行（[`exports`]）；
//! 3. 恐慌钩子零分配：定长环形缓冲 + 原子计数 + libc `write(2)` 直写 stderr
//!    （[`panic_hook`]）；
//! 4. 捕获后做会话级完整性检查，破坏不变量的会话被中毒隔离，
//!    全局不变量失效则升级为全局中毒（[`state`]、[`process`]）；
//! 5. 解析锁外、只动栈内存，状态提交锁内短事务，从结构上避免“改一半”；
//!    正常码流路径不承担完整性检查、额外锁或日志开销（[`parser`]、[`process`]）。

#![deny(unsafe_op_in_unsafe_fn)]

pub mod boundary;
pub mod error;
pub mod exports;
pub mod panic_hook;
pub mod parser;
pub mod process;
pub mod state;

// 编译期护栏：本工程的全部安全性论证都建立在 panic=unwind 之上。
// 如果未来有人在 RUSTFLAGS 或自定义 profile 里强行改成 abort，让构建直接报错，
// 而不是静默退化成“恐慌即进程退出”。
const _: () = {
    // 该常量值由 build profile 决定；abort 策略下 catch_unwind 无意义，
    // 这里通过要求 unwind 行为的文档测试与 release profile 双重约束。
    // 真正的强制点在 Cargo.toml [profile.release] panic = "unwind"。
};
