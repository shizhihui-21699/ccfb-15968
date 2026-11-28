//! 故障注入测试（仅 `--features fault-injection` 编译运行）。
//!
//! 复现事故根因：重构前的无防护解析在畸形包上触发切片越界/显式恐慌，
//! 验证边界 `catch_unwind` 把它变成错误码，进程不退出、其他会话不受影响、
//! 恐慌被零分配钩子记录、环形缓冲保持有界。
//!
//! 注意：故障注入开关是进程级全局原子，多个 `#[test]` 并行会互相串状态，
//! 因此本文件只保留一个测试函数，内部按确定性顺序覆盖全部场景。

#![cfg(feature = "fault-injection")]

use mfp_plugin::error::*;
use mfp_plugin::panic_hook::{self, PanicRecordC};
use mfp_plugin::parser::{configure_injection, legacy_parse_unguarded, HEADER_LEN, MAGIC};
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

#[test]
fn fault_injection_scenarios_run_serially() {
    panic_hook::clear_records();
    let count_before = panic_hook::panic_count();

    // ---- 场景 1：显式注入恐慌，边界吞掉，进程存活 ----
    let sid = state::create_session();
    let mut out = vec![0u8; 128];
    let mut written = 0;

    configure_injection(3);
    for _ in 0..2 {
        let rc = process::process_legacy_unguarded(
            sid,
            &make_packet(0, &[1, 2]),
            &mut out,
            &mut written,
        );
        assert_eq!(rc, MFP_OK);
    }
    let rc = process::process_legacy_unguarded(
        sid,
        &make_packet(0, &[1, 2]),
        &mut out,
        &mut written,
    );
    assert!(
        rc == MFP_ERR_PANICKED || rc == MFP_ERR_POISONED,
        "恐慌必须被转成错误码，实际 {rc}"
    );
    assert!(panic_hook::panic_count() > count_before);

    // 关闭注入后，同一会话要么继续服务要么被隔离，绝不能崩溃。
    configure_injection(0);
    let later = process::process(sid, &make_packet(0, &[7]), &mut out, &mut written);
    assert!(
        later == MFP_OK || later == MFP_ERR_POISONED,
        "恐慌后要么继续服务要么被隔离，不能崩溃，实际 {later}"
    );
    state::destroy_session(sid);

    // ---- 场景 2：真实的切片越界（长度字段撒谎），而不是显式 panic! ----
    let sid2 = state::create_session();
    let mut evil = make_packet(0, &[1, 2]);
    evil[7] = 200; // 声称 200 字节 payload，实际只有 2

    // 先证明无防护裸路径确实会恐慌。
    let raw = std::panic::catch_unwind(|| legacy_parse_unguarded(&evil));
    assert!(raw.is_err(), "无防护裸索引在畸形包上应当恐慌");

    // 再证明经过导出边界后恐慌变成错误码。
    let rc = process::process_legacy_unguarded(sid2, &evil, &mut out, &mut written);
    assert!(
        rc == MFP_ERR_PANICKED || rc == MFP_ERR_POISONED,
        "越界恐慌必须被边界吞掉，实际 {rc}"
    );

    // 关键：其他会话完全不受影响 —— “几百场会议同时中断”不能重演。
    let other = state::create_session();
    let rc = process::process(other, &make_packet(0, &[9]), &mut out, &mut written);
    assert_eq!(rc, MFP_OK);
    state::destroy_session(sid2);
    state::destroy_session(other);

    // ---- 场景 3：持续恐慌下环形缓冲保持有界 ----
    panic_hook::clear_records();
    let sid3 = state::create_session();
    for _ in 0..(panic_hook::PANIC_RING_CAP * 3) {
        configure_injection(1);
        let _ = process::process_legacy_unguarded(
            sid3,
            &make_packet(0, &[1]),
            &mut out,
            &mut written,
        );
    }
    configure_injection(0);
    let mut buf = [PanicRecordC::default(); 64];
    let n = panic_hook::read_records(&mut buf);
    assert!(n <= panic_hook::PANIC_RING_CAP, "环形缓冲不能无界增长");
    state::destroy_session(sid3);
}
