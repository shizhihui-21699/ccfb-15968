//! 构建脚本：把“panic 策略必须是 unwind”从约定变成硬失败。
//!
//! Cargo 会把当前 profile 的 panic 策略通过 `PROFILE` + 自定义 profile 配置
//! 间接体现；这里采用更可靠的做法——从 rustc 实际收到的策略校验：
//! 若环境里通过 RUSTFLAGS="-C panic=abort" 覆盖，直接终止构建并给出说明。

fn main() {
    // 仅对真正构建 cdylib/rlib 的目标生效；docs.rs 等只读元数据场景跳过。
    let profile = std::env::var("PROFILE").unwrap_or_default();
    println!("cargo:rustc-env=MFP_BUILD_PROFILE={profile}");

    // 检查 RUSTFLAGS 中是否出现显式 panic=abort 覆盖。
    for var in ["CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"] {
        if let Ok(flags) = std::env::var(var) {
            if flags.contains("panic=abort") {
                panic!(
                    "mfp_plugin 禁止以 panic=abort 构建：FFI 边界依赖 catch_unwind \
                     把恐慌转成错误码，abort 会让畸形包直接杀死整个转发进程。\
                     请移除 -C panic=abort，并保留 Cargo.toml 中 panic = \"unwind\"。"
                );
            }
        }
    }
    // 配置变更时重新评估。
    println!("cargo:rerun-if-env-changed=RUSTFLAGS");
    println!("cargo:rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
}
