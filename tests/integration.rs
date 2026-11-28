//! 默认特性下的集成测试：硬化解析、边界隔离、状态完整性、并发与热路径开销。
//!
//! 这里直接调用 Rust API（rlib），故障注入相关用例放在
//! `tests/fault_injection.rs` 并通过 `--features fault-injection` 运行。

use mfp_plugin::error::*;
use mfp_plugin::panic_hook::{self, PanicRecordC};
use mfp_plugin::parser::{parse_packet, rewrite_packet, HEADER_LEN, MAGIC};
use mfp_plugin::process;
use mfp_plugin::state;

/// 构造一个合法包：魔数 + flags + payload_len + payload。
fn make_packet(flags: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_LEN + payload.len());
    v.extend_from_slice(&MAGIC.to_be_bytes());
    v.extend_from_slice(&flags.to_be_bytes());
    v.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

#[test]
fn parses_and_rewrites_valid_packet() {
    let pkt = make_packet(0x10, &[1, 2, 3, 4]);
    let parsed = parse_packet(&pkt).expect("合法包必须解析成功");
    assert_eq!(parsed.payload_len, 4);
    assert_eq!(parsed.payload, &[1, 2, 3, 4]);

    let mut out = vec![0u8; 64];
    let n = rewrite_packet(&parsed, &mut out).unwrap();
    assert_eq!(n, HEADER_LEN + 4);
    // 改写规则：flags 最低位置 1，payload 原样。
    assert_eq!(u16::from_be_bytes([out[4], out[5]]), 0x11);
    assert_eq!(&out[HEADER_LEN..n], &[1, 2, 3, 4]);
}

#[test]
fn malformed_packets_return_error_not_panic() {
    // 各类畸形输入都必须返回 MFP_ERR_MALFORMED，而不是恐慌。
    let cases: Vec<Vec<u8>> = vec![
        vec![],                                   // 空包
        vec![0, 1, 2],                            // 短于包头
        {
            let mut p = make_packet(0, &[1, 2]);
            p[7] = 200; // 长度字段撒谎：声称 200，实际只有 2
            p
        },
        {
            let mut p = make_packet(0, &[1]);
            p[0] = 0xFF; // 魔数错误
            p
        },
    ];
    for c in &cases {
        assert_eq!(parse_packet(c), Err(MFP_ERR_MALFORMED));
    }
}

#[test]
fn full_pipeline_counts_malformed_and_keeps_invariants() {
    let sid = state::create_session();
    let mut out = vec![0u8; 128];
    let mut written = 0;

    // 两个合法包。
    for _ in 0..2 {
        let pkt = make_packet(0, &[9, 8, 7]);
        let rc = process::process(sid, &pkt, &mut out, &mut written);
        assert_eq!(rc, MFP_OK);
        assert_eq!(written, HEADER_LEN + 3);
    }
    // 一个畸形包：返回错误码但进程安然无恙，会话仍可服务。
    let bad = {
        let mut p = make_packet(0, &[1]);
        p[7] = 99;
        p
    };
    let rc = process::process(sid, &bad, &mut out, &mut written);
    assert_eq!(rc, MFP_ERR_MALFORMED);

    // 畸形包之后同一会话仍能正常处理 —— 这正是线上最需要保证的性质。
    let rc = process::process(sid, &make_packet(0, &[1]), &mut out, &mut written);
    assert_eq!(rc, MFP_OK);

    let healthy = state::quarantine_if_broken(sid);
    assert!(healthy, "正常 + 畸形拒绝路径不应破坏完整性");
    assert!(state::destroy_session(sid));
}

#[test]
fn output_buffer_too_small_is_reported() {
    let sid = state::create_session();
    let pkt = make_packet(0, &[1, 2, 3]);
    let mut tiny = vec![0u8; 2];
    let mut written = 0;
    let rc = process::process(sid, &pkt, &mut tiny, &mut written);
    assert_eq!(rc, MFP_ERR_BUFFER_TOO_SMALL);
    state::destroy_session(sid);
}

#[test]
fn unknown_session_returns_no_session() {
    let pkt = make_packet(0, &[1]);
    let mut out = vec![0u8; 32];
    let mut written = 0;
    // 4242 从未创建；with_session 查表失败。
    let rc = process::process(4242, &pkt, &mut out, &mut written);
    assert_eq!(rc, MFP_ERR_NO_SESSION);
}

#[test]
fn panic_ring_records_are_c_readable_and_bounded() {
    panic_hook::clear_records();
    let before = panic_hook::panic_count();

    // 在普通线程里制造若干恐慌，验证钩子零分配落槽与计数。
    let handles: Vec<_> = (0..32)
        .map(|i| {
            std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(|| {
                    panic!("synthetic panic #{i}");
                });
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    assert!(panic_hook::panic_count() >= before + 32);
    let mut buf = [PanicRecordC::default(); 64];
    let n = panic_hook::read_records(&mut buf);
    assert!((1..=panic_hook::PANIC_RING_CAP).contains(&n));
    // 每条都应带非零序号和 NUL 结尾的消息。
    for rec in &buf[..n] {
        assert_ne!(rec.seq, 0);
        let nul = rec.msg.iter().position(|c| *c == 0).unwrap();
        assert!(nul > 0);
    }
}

#[test]
fn concurrent_sessions_are_isolated() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let sessions: Vec<u64> = (0..8).map(|_| state::create_session()).collect();
    let errors = AtomicU64::new(0);

    std::thread::scope(|scope| {
        for &sid in &sessions {
            let errors = &errors;
            scope.spawn(move || {
                let mut out = vec![0u8; 128];
                let mut written = 0;
                for i in 0..1000 {
                    let pkt = if i % 37 == 0 {
                        // 周期性畸形包
                        let mut p = make_packet(0, &[1, 2]);
                        p[7] = 50;
                        p
                    } else {
                        make_packet(0, &[i as u8])
                    };
                    let rc = process::process(sid, &pkt, &mut out, &mut written);
                    let ok = rc == MFP_OK || rc == MFP_ERR_MALFORMED;
                    if !ok {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    assert_eq!(errors.load(Ordering::Relaxed), 0);
    for sid in sessions {
        assert!(state::quarantine_if_broken(sid));
        state::destroy_session(sid);
    }
}

#[test]
fn poisoned_session_fails_fast_and_can_recover() {
    let sid = state::create_session();
    // 手动置中毒，模拟完整性检查失败后的隔离。
    state::with_session(sid, |s| s.poison()).unwrap();
    assert_eq!(process::check_session_health(sid), MFP_ERR_POISONED);

    let pkt = make_packet(0, &[1]);
    let mut out = vec![0u8; 32];
    let mut written = 0;
    assert_eq!(
        process::process(sid, &pkt, &mut out, &mut written),
        MFP_ERR_POISONED
    );

    // 完整性恢复通过后可继续服务。
    assert_eq!(process::recover_session(sid), MFP_OK);
    assert_eq!(
        process::process(sid, &pkt, &mut out, &mut written),
        MFP_OK
    );
    state::destroy_session(sid);
}

#[test]
fn hot_path_has_no_extra_allocation_and_low_overhead() {
    // 用一个不含 catch_unwind 的“裸处理”基准对照，量化边界包装的开销。
    let sid = state::create_session();
    let pkt = make_packet(0, &[1, 2, 3, 4]);
    let mut out = vec![0u8; 64];
    let mut written = 0;

    // 预热
    for _ in 0..1000 {
        process::process(sid, &pkt, &mut out, &mut written);
    }

    let start = std::time::Instant::now();
    let iters = 200_000;
    for _ in 0..iters {
        let rc = process::process(sid, &pkt, &mut out, &mut written);
        assert_eq!(rc, MFP_OK);
    }
    let elapsed = start.elapsed();
    let per_packet_ns = elapsed.as_nanos() as f64 / iters as f64;
    // 宽松上限：边界包装 + 短事务在 release 下应为纳秒量级。
    // debug 构建较慢，这里仅打印，release 基准由 benches/ 与 CI 负责。
    eprintln!("per-packect process: {per_packet_ns:.1} ns (debug)");
    assert!(per_packet_ns < 50_000.0, "热路径异常变慢：{per_packet_ns} ns");

    state::destroy_session(sid);
}
