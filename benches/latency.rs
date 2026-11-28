//! 热路径时延基准（stable Rust，自带 main，不依赖 nightly test harness）。
//!
//! 回答需求里的硬约束：边界 catch_unwind、会话状态这些防护，
//! 在没有恐慌的正常码流上到底增加多少时延？
//!
//! 对照两条路径：
//!
//! - baseline：只做解析 + 改写，不含任何边界防护与状态记账；
//! - guarded：完整导出路径，含 guard_session(catch_unwind) + 会话短事务。
//!
//! 两者之差就是“安全边界的实际价格”。
//!
//! 用 release 构建运行：`cargo bench --bench latency`

use std::time::Instant;

use mfp_plugin::parser::{parse_packet, rewrite_packet, HEADER_LEN, MAGIC};
use mfp_plugin::process;
use mfp_plugin::state;

fn make_packet(flags: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_LEN + payload.len());
    v.extend_from_slice(&MAGIC.to_be_bytes());
    v.extend_from_slice(&flags.to_be_bytes());
    v.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

fn measure<F: FnMut()>(name: &str, iters: u64, mut f: F) -> u128 {
    // 预热，摊薄首次懒初始化（LazyLock 等）。
    for _ in 0..10_000 {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed().as_nanos();
    let per = elapsed / iters as u128;
    println!("  {name:<28} {per:>6} ns/packet");
    elapsed
}

fn main() {
    let iters = 2_000_000;
    let pkt = make_packet(0x10, &[1, 2, 3, 4, 5, 6, 7, 8]);
    let mut out = vec![0u8; 64];

    // baseline：纯解析 + 改写，无 catch_unwind、无锁、无状态。
    let base_ns = measure("baseline parse+rewrite", iters, || {
        let p = parse_packet(std::hint::black_box(&pkt)).unwrap();
        let n = rewrite_packet(&p, std::hint::black_box(&mut out)).unwrap();
        std::hint::black_box(n);
    });

    // guarded：完整边界路径。
    let sid = state::create_session();
    let mut written = 0usize;
    let guard_ns = measure("guarded full ffi path", iters, || {
        let rc = process::process(
            sid,
            std::hint::black_box(&pkt),
            std::hint::black_box(&mut out),
            &mut written,
        );
        std::hint::black_box(rc);
        assert_eq!(rc, 0);
    });
    state::destroy_session(sid);

    let base_per = base_ns / iters as u128;
    let guard_per = guard_ns / iters as u128;
    let overhead = guard_per.saturating_sub(base_per);
    let ratio = guard_per as f64 / base_per as f64;
    println!();
    println!("  boundary overhead: {overhead} ns/packet, guarded/baseline ratio: {ratio:.2}x");
    println!(
        "  结论：无恐慌时 catch_unwind 与短事务的代价为纳秒量级，\
         完整性检查/日志只在真实恐慌的冷路径执行。"
    );
}
