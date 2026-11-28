//! 恐慌钩子与恐慌事件环形缓冲。
//!
//! # 为什么钩子必须零分配
//! 恐慌可能本身就是分配器故障、OOM 或锁中毒触发的。如果钩子里再走
//! `println!` / `format!` / `String` / `Vec` 这些会分配、会获取 std 内部锁的路径，
//! 就可能在钩子内部二次恐慌（double panic），进程直接 abort，边界隔离形同虚设。
//!
//! 因此本模块严格遵守：
//! - 只使用定长数组、原子量和 [`std::sync::Mutex`]（锁在 catch_unwind 接住恐慌后
//!   一定会被正常释放，不会中毒遗留）；
//! - 向 stderr 写日志走 libc 的 `write(2)` 原始系统调用封装，不经 std 的缓冲与锁；
//! - 不解析 `panic payload` 为 `String`，只对 `&'static str` / `String` 做零分配的
//!   向下引用转换后按字节拷贝进定长缓冲。

use std::ffi::c_char;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};

/// 环形缓冲槽位数（2 的幂便于取模，可按线上恐慌突发量调整）。
pub const PANIC_RING_CAP: usize = 16;
/// 每条记录各文本字段的定长上限，末尾强制 NUL。
const MSG_LEN: usize = 256;
const FILE_LEN: usize = 128;
const PANIC_HOOK_LINE_UNKNOWN: u32 = u32::MAX;

/// 单个恐慌事件的定长记录，全部由 `Copy` 字段构成，记录过程不触发分配。
#[derive(Clone, Copy)]
pub struct PanicRecord {
    /// 进程内单调递增的恐慌序号，0 表示空槽。
    pub seq: u64,
    /// 源码行号，`u32::MAX` 表示未知。
    pub line: u32,
    /// 恐慌消息（尽力写入，超长截断，保证 NUL 结尾）。
    pub msg: [u8; MSG_LEN],
    /// 源文件路径（尽力写入，保证 NUL 结尾）。
    pub file: [u8; FILE_LEN],
}

impl Default for PanicRecord {
    fn default() -> Self {
        Self {
            seq: 0,
            line: PANIC_HOOK_LINE_UNKNOWN,
            msg: [0; MSG_LEN],
            file: [0; FILE_LEN],
        }
    }
}

/// 环形缓冲中的一个槽。槽独立加锁，多个线程同时恐慌时只竞争对应槽。
struct Slot {
    guard: Mutex<()>,
    record: Mutex<PanicRecord>,
}

impl Slot {
    const fn new() -> Self {
        Self {
            guard: Mutex::new(()),
            record: Mutex::new(PanicRecord {
                seq: 0,
                line: PANIC_HOOK_LINE_UNKNOWN,
                msg: [0; MSG_LEN],
                file: [0; FILE_LEN],
            }),
        }
    }
}

struct Ring {
    slots: [Slot; PANIC_RING_CAP],
    /// 下一条要写入的序号（从 1 开始，0 留给“空槽”语义）。
    next_seq: AtomicU64,
}

static RING: Ring = Ring {
    slots: [const { Slot::new() }; PANIC_RING_CAP],
    // 首条记录经 fetch_add(1) 后得到 seq = 1，0 保留给“空槽”语义。
    next_seq: AtomicU64::new(0),
};

/// 进程内恐慌总数（含被成功接住、没有造成任何危害的恐慌），供监控埋点读取。
static PANIC_COUNT: AtomicU64 = AtomicU64::new(0);

/// 把 `src` 拷贝进定长 `dst`，超长截断并保证最后一个字节是 NUL。
/// 纯内存操作，不分配。
fn put_cstr(dst: &mut [u8], src: &[u8]) {
    let n = dst.len();
    let take = src.len().min(n - 1);
    dst[..take].copy_from_slice(&src[..take]);
    // copy_from_slice 已把 take..n-1 之外的区域保留为原值，这里统一收尾。
    for b in dst.iter_mut().take(n).skip(take) {
        *b = 0;
    }
}

/// 不经 std 缓冲/锁，直接向 stderr 写一段字节。`write(2)` 是异步信号安全的，
/// 即使恐慌发生在持有 std 锁的上下文里也不会自死锁。
fn write_stderr(bytes: &[u8]) {
    // SAFETY: fd 2 在进程生命周期内始终有效；bytes 是合法切片，长度可信。
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            bytes.as_ptr() as *const libc::c_void,
            bytes.len(),
        );
    }
}

/// 实际的恐慌钩子。整个函数体不允许出现任何可能分配或恐慌的操作。
fn hook(info: &PanicHookInfo<'_>) {
    let seq = RING.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
    PANIC_COUNT.fetch_add(1, Ordering::Relaxed);

    // payload 只做引用级向下转换，不 format、不 to_string()，零分配。
    let payload = info.payload();
    let msg_bytes: &[u8] = if let Some(s) = payload.downcast_ref::<&'static str>() {
        s.as_bytes()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_bytes()
    } else {
        b"non-string panic payload"
    };

    let location = info.location();
    let file_bytes = location
        .map(|l| l.file().as_bytes())
        .unwrap_or(b"<unknown>");
    let line = location.map(|l| l.line()).unwrap_or(PANIC_HOOK_LINE_UNKNOWN);

    let idx = ((seq - 1) as usize) % PANIC_RING_CAP;
    let slot = &RING.slots[idx];

    // guard 用于保证同槽写入串行化；try_lock 失败说明同一槽正有另一个线程在写，
    // 绝不阻塞恐慌路径，直接放弃本次落槽（计数仍已递增，stderr 仍会输出）。
    if let Ok(_g) = slot.guard.try_lock() {
        if let Ok(mut rec) = slot.record.try_lock() {
            rec.seq = seq;
            rec.line = line;
            put_cstr(&mut rec.msg, msg_bytes);
            put_cstr(&mut rec.file, file_bytes);
        }
    }

    // 宿主打点的兜底通道：固定前缀 + 序号，全部走栈上定长缓冲，无堆分配。
    write_stderr(b"[mfp_plugin] panic caught, seq=");
    let mut num_buf = [0u8; 20]; // u64 最多 20 位十进制
    let (start, n) = write_u64(&mut num_buf, seq);
    write_stderr(&num_buf[start..start + n]);
    write_stderr(b" msg=");
    // 消息有界输出：只借用原切片的前 MSG_LEN-1 字节，连栈拷贝都省掉。
    let bounded = &msg_bytes[..msg_bytes.len().min(MSG_LEN - 1)];
    write_stderr(bounded);
    write_stderr(b"\n");
}

/// 把 u64 写成十进制写入栈缓冲，返回 (起始下标, 数字位数)。
/// 数字从缓冲尾部反向填充，因此有效切片是 `buf[start..start+n]`。
/// 纯算术 + 栈内存，不分配。
fn write_u64(buf: &mut [u8; 20], mut v: u64) -> (usize, usize) {
    if v == 0 {
        buf[0] = b'0';
        return (0, 1);
    }
    let mut pos = buf.len();
    let end = pos;
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    (pos, end - pos)
}

static INSTALL: Once = Once::new();

/// 安装恐慌钩子。幂等，可重复调用。插件 `mfp_init` 会调用；
/// 即使宿主忘记初始化，第一个导出函数的边界包装也会惰性安装。
pub fn install() {
    INSTALL.call_once(|| {
        std::panic::set_hook(Box::new(hook));
    });
}

/// 进程内累计恐慌次数。
pub fn panic_count() -> u64 {
    PANIC_COUNT.load(Ordering::Relaxed)
}

/// 与 C 头文件 `mfp_plugin.h` 中 `mfp_panic_record` 一一对应的透明结构。
/// 所有字符数组均 NUL 结尾，宿主按普通字符串读取即可。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PanicRecordC {
    pub seq: u64,
    pub line: u32,
    pub _reserved: u32,
    pub msg: [c_char; MSG_LEN],
    pub file: [c_char; FILE_LEN],
}

impl Default for PanicRecordC {
    fn default() -> Self {
        Self {
            seq: 0,
            line: PANIC_HOOK_LINE_UNKNOWN,
            _reserved: 0,
            msg: [0; MSG_LEN],
            file: [0; FILE_LEN],
        }
    }
}

impl From<PanicRecord> for PanicRecordC {
    fn from(r: PanicRecord) -> Self {
        // 数组按字节同构，u8 -> c_char 逐枚拷贝，不分配。
        let mut msg = [0 as c_char; MSG_LEN];
        let mut file = [0 as c_char; FILE_LEN];
        for (i, b) in r.msg.iter().enumerate() {
            msg[i] = *b as c_char;
        }
        for (i, b) in r.file.iter().enumerate() {
            file[i] = *b as c_char;
        }
        Self {
            seq: r.seq,
            line: r.line,
            _reserved: 0,
            msg,
            file,
        }
    }
}

/// 读出最近的恐慌记录，按时间从旧到新排列，最多 `cap` 条，返回实际写入条数。
/// 空槽、被锁住的槽会被跳过。
pub fn read_records(out: &mut [PanicRecordC]) -> usize {
    let mut written = 0;
    let total = PANIC_COUNT.load(Ordering::Relaxed) as usize;
    let newest = RING.next_seq.load(Ordering::Relaxed);
    if total == 0 || newest == 0 {
        return 0;
    }
    // 环形缓冲里最旧一条的序号。
    let oldest = total.saturating_sub(PANIC_RING_CAP) as u64 + 1;
    let mut seq = oldest;
    while seq <= newest && written < out.len() {
        let idx = ((seq - 1) as usize) % PANIC_RING_CAP;
        if let Ok(rec) = RING.slots[idx].record.try_lock() {
            if rec.seq == seq {
                out[written] = (*rec).into();
                written += 1;
            }
        }
        seq += 1;
    }
    written
}

/// 清空环形缓冲（计数不归零，保留累计值用于监控）。
pub fn clear_records() {
    for slot in RING.slots.iter() {
        if let Ok(mut rec) = slot.record.try_lock() {
            *rec = PanicRecord::default();
        }
    }
}
