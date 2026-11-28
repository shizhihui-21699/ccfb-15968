//! 硬化后的码流解析与改写。
//!
//! # 事故根因与对应措施
//! 线上的崩溃链是“畸形包 → 裸切片索引越界 / 手工 `try_into().unwrap()` →
//! 恐慌 → 展开穿过 C 帧 → abort”。本模块从写法上消灭恐慌来源：
//!
//! - 所有输入访问都经 [`CheckedReader`]，越界返回 `Err(Malformed)` 而不是恐慌；
//! - 不出现任何裸 `buf[i]` 定长索引、`unwrap()` / `expect()` / 切片算术；
//! - 解析只读借用宿主缓冲（零拷贝），产出栈上的 [`ParsedPacket`] 视图；
//! - 改写写入调用方提供的输出缓冲，长度同样逐字节校验，插件自身不按输入大小分配。

use crate::error::{MFP_ERR_BUFFER_TOO_SMALL, MFP_ERR_MALFORMED};

/// 包头魔数 "MFP1"。
pub const MAGIC: u32 = 0x4D46_5031;
pub const HEADER_LEN: usize = 8;

/// 有界游标：每一次读取都做显式边界检查，越界即返回错误，绝不恐慌。
pub struct CheckedReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CheckedReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// 读取 n 字节的子切片。长度不足返回畸形错误而不是越界恐慌。
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], i32> {
        let end = self.pos.checked_add(n).ok_or(MFP_ERR_MALFORMED)?;
        if end > self.buf.len() {
            return Err(MFP_ERR_MALFORMED);
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub fn read_u16(&mut self) -> Result<u16, i32> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn read_u32(&mut self) -> Result<u32, i32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// 解析得到的包视图：全部是标量或对输入缓冲的借用，自身不拥有堆内存。
#[derive(Debug, PartialEq, Eq)]
pub struct ParsedPacket<'a> {
    pub flags: u16,
    pub payload_len: usize,
    pub payload: &'a [u8],
}

/// 解析一个码流包。任何结构不符都返回 [`MFP_ERR_MALFORMED`]，
/// 这是数据面的正常拒绝路径，不会恐慌。
pub fn parse_packet(input: &[u8]) -> Result<ParsedPacket<'_>, i32> {
    let mut r = CheckedReader::new(input);
    if r.remaining() < HEADER_LEN {
        return Err(MFP_ERR_MALFORMED);
    }
    let magic = r.read_u32()?;
    if magic != MAGIC {
        return Err(MFP_ERR_MALFORMED);
    }
    let flags = r.read_u16()?;
    let payload_len = r.read_u16()? as usize;

    // 声明长度与实际剩余长度必须一致，防止“长度字段撒谎”类畸形包。
    if r.remaining() != payload_len {
        return Err(MFP_ERR_MALFORMED);
    }
    let payload = r.take(payload_len)?;
    Ok(ParsedPacket {
        flags,
        payload_len,
        payload,
    })
}

/// 把解析后的包改写进调用方提供的输出缓冲。
///
/// 示例策略（真实插件里替换为降噪 / 码流改写算法）：
/// 原样拷贝并把 flags 的最低位翻转成“已处理”标记。全程栈上操作，
/// 输出长度 == 输入长度，逐字节校验输出容量。
pub fn rewrite_packet(pkt: &ParsedPacket<'_>, out: &mut [u8]) -> Result<usize, i32> {
    let total = HEADER_LEN + pkt.payload_len;
    if out.len() < total {
        return Err(MFP_ERR_BUFFER_TOO_SMALL);
    }
    out[..HEADER_LEN].copy_from_slice(&[
        (MAGIC >> 24) as u8,
        (MAGIC >> 16) as u8,
        (MAGIC >> 8) as u8,
        MAGIC as u8,
        ((pkt.flags | 0x0001) >> 8) as u8,
        (pkt.flags | 0x0001) as u8,
        (pkt.payload_len >> 8) as u8,
        pkt.payload_len as u8,
    ]);
    out[HEADER_LEN..total].copy_from_slice(pkt.payload);
    Ok(total)
}

// ---------------------------------------------------------------------------
// 遗留缺陷复现：只在 fault-injection 特性开启时编译，生产构建不存在这些代码路径
// ---------------------------------------------------------------------------

#[cfg(feature = "fault-injection")]
mod fault {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 再处理 N 个包后注入一次越界恐慌（0 表示关闭注入）。
    static INJECT_AFTER: AtomicU64 = AtomicU64::new(0);
    static INJECT_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub fn configure_injection(after: u64) {
        INJECT_AFTER.store(after, Ordering::Relaxed);
        INJECT_COUNTER.store(0, Ordering::Relaxed);
    }

    /// 模拟重构前的危险写法：信任长度字段、直接裸索引。
    /// 畸形包（payload_len 大于实际缓冲）会在这里触发 slice 越界恐慌。
    pub fn legacy_parse_unguarded(input: &[u8]) -> ParsedPacket<'_> {
        let after = INJECT_AFTER.load(Ordering::Relaxed);
        if after != 0 && INJECT_COUNTER.fetch_add(1, Ordering::Relaxed) + 1 == after {
            // 显式模拟“解包失败引发恐慌”这一类历史缺陷
            panic!("injected fault: malformed stream packet (legacy unguarded path)");
        }
        let claimed_len = u16::from_be_bytes([input[6], input[7]]) as usize;
        let payload = &input[HEADER_LEN..HEADER_LEN + claimed_len]; // 越界即恐慌
        ParsedPacket {
            flags: u16::from_be_bytes([input[4], input[5]]),
            payload_len: claimed_len,
            payload,
        }
    }
}

#[cfg(feature = "fault-injection")]
pub use fault::{configure_injection, legacy_parse_unguarded};
