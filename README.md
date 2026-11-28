# mfp_plugin —— 媒体转发 Rust 插件的 FFI 边界安全设计

## 1. 事故背景与根因

媒体转发服务器主体是 C，降噪 / 码流改写插件是 Rust，通过导出的 C 接口被宿主回调。
线上一个畸形码流包触发了 Rust 插件里的切片越界和解包失败，引发恐慌（panic）。
恐慌沿栈展开时穿过了 C 栈帧——C 没有 Rust 的展开语义，这本身是**未定义行为**；
新版 rustc 对“恐慌穿过 `extern "C"` 边界”直接改为 **abort 整个进程**，
于是转发进程退出，几百场会议同时中断。

崩溃链：

```
畸形包 → 裸切片索引越界 / try_into().unwrap() 恐慌
       → 展开进入 extern "C" 边界（UB）
       → rustc 直接 abort
       → 整个转发进程死亡，所有会议中断
```

本工程把这条链在每一环都堵死，并满足全部约束。

## 2. 设计如何逐条落地约束

### 2.1 每个导出函数在边界捕获恐慌，转成错误码

`src/boundary.rs` 提供两个唯一收口：

- `guard(F)`：无会话上下文的导出用，`catch_unwind` 捕获后返回 `MFP_ERR_PANICKED`；
- `guard_session(session_id, F)`：数据面导出用，捕获后额外做完整性检查与隔离决策。

`src/exports.rs` 里**每一个** `#[no_mangle] extern "C"` 函数都经过这两个收口之一，
没有任何导出能把恐慌带到 C 侧。`Box<dyn Any>` 恐慌负载绝不跨边界，
只在恐慌钩子里做零分配的引用级处理。

### 2.2 区分需要跨语言展开的接口

两类 ABI 明确分开（`src/exports.rs`）：

| 接口 | ABI | 恐慌行为 | 适用宿主 |
|---|---|---|---|
| `mfp_process` 等绝大多数 | `extern "C"` | 一律在 Rust 侧吞掉转错误码 | 纯 C 宿主（默认、推荐） |
| `mfp_process_unwind` | `extern "C-unwind"`（1.81 稳定） | 先 catch，仅白名单致命恐慌才 `resume_unwind` 放行 | 支持展开的 C++ 宿主 |

关键点：**即使是 C-unwind 接口也先 `catch_unwind` 一次**，由 `should_resume`
白名单决定是否放行，杜绝任意畸形包恐慌直接穿透。当前策略最保守——全部吞掉。

### 2.3 恐慌钩子里不分配内存

`src/panic_hook.rs` 的钩子严格零堆分配：

- 定长数组环形缓冲（`PanicRecord`，16 槽）+ 原子序号/计数，无 `String`/`Vec`/`format!`；
- payload 只做 `downcast_ref::<&str>()` / `::<String>()` 的引用转换，按字节拷进定长缓冲；
- stderr 日志走 `libc::write(2)` 原始系统调用（异步信号安全，不碰 std 的锁，避免自死锁）；
- 整数转十进制用栈上 20 字节缓冲手写 itoa，不经过 `Display`/`to_string`；
- 槽锁用 `try_lock`，竞争失败直接放弃落槽但不阻塞恐慌路径，计数仍递增。

这样即使恐慌本身由 OOM / 锁中毒触发，钩子也不会二次恐慌导致 abort。

### 2.4 捕获后做完整性检查，再决定是否继续服务

`src/state.rs` 的 `SessionState::verify_integrity` 显式核对内部不变量
（`ok + malformed <= in`、`panics_caught <= in`、计数器无溢出）。

`guard_session` 捕获恐慌后的决策：

- 完整性通过 → 返回 `MFP_ERR_PANICKED`，会话继续服务；
- 完整性失败 → 会话**中毒（poison）隔离**，后续调用快速返回 `MFP_ERR_POISONED`；
- 注册表级 `Mutex` 中毒等全局不变量失效 → 升级为**全局中毒**，全插件停止服务；
- 宿主可通过 `mfp_session_health` 探测、`mfp_session_recover` 在复核通过后恢复。

### 2.5 全局状态可能在恐慌中被改一半

两层防御：

1. **结构性防御（首选）**：`src/process.rs` 把处理拆成两阶段——
   解析/改写在**会话锁外**、只动栈上局部变量和入参借用，恐慌时共享状态原封不动；
   状态提交在**锁内短事务**，闭包内只有整数运算和字段写入，属“不可恐慌区”。
2. **检测性防御（兜底）**：持锁区万一仍恐慌，Rust 会让该 `Mutex` 中毒，
   下一次 `lock()` 返回 `PoisonError`，代码据此升级全局中毒，绝不带着半残状态继续。

### 2.6 正常码流处理时延不能增加

完整性检查、会话锁外的额外日志、环形缓冲写入都只在**真实恐慌的冷路径**执行。
正常路径上 `catch_unwind` 仅是一次多返回目标的调用封装。`benches/latency.rs`
在 release 下实测（200 万包，Apple Silicon）：

```
baseline parse+rewrite   2 ns/packet
guarded full ffi path   11 ns/packet
边界绝对开销              9 ns/packet
```

纳秒级，相对真实网络抖动可忽略；解析对宿主缓冲零拷贝，插件不按输入大小分配。

## 3. 工程结构

```
Cargo.toml              panic="unwind" 硬约束 + fault-injection 特性
build.rs               检测到 RUSTFLAGS 含 panic=abort 直接构建失败
src/
  error.rs             i32 状态码，C ABI 友好
  panic_hook.rs        零分配恐慌钩子 + 定长环形缓冲
  boundary.rs          catch_unwind 收口、指针校验、C-unwind 放行策略
  state.rs             会话注册表、中毒标志、完整性检查、恢复通道
  parser.rs            有界游标、零拷贝解析（无裸索引/unwrap）
  process.rs           锁外解析 + 锁内短事务的两阶段流水线
  exports.rs           全部 #[no_mangle] 导出（C 与 C-unwind 两类）
include/mfp_plugin.h   C 头文件，结构体与状态码同构
host/host_demo.c       C 宿主端到端演示
tests/                 集成测试 + 故障注入测试
benches/latency.rs     热路径时延基准
```

## 4. 构建与验证

```bash
# 常规构建与测试
cargo test

# 故障注入测试（复现事故：越界恐慌被边界吞掉，进程不退出，其他会话不受影响）
cargo test --features fault-injection

# 时延基准
cargo bench --bench latency

# 静态检查
cargo clippy --all-features --all-targets

# 验证 panic=abort 会被构建护栏拒绝
RUSTFLAGS="-C panic=abort" cargo build   # 预期：build.rs 报错中止

# C 宿主端到端演示
./host/run_demo.sh
```

`run_demo.sh` 的实际输出证明：正常包 `rc=0`、畸形包 `rc=-4`、
注入恐慌 `rc=-6` 且**宿主进程存活**、恐慌后正常包仍 `rc=0`，
C 侧还能读到带文件名/行号的恐慌记录。

## 5. 上线前还需在真实工程补齐的点

本仓库是自包含参考实现，落到生产插件时还应注意：

1. **强制 `panic=unwind` 的 CI 门禁**：本工程用 `build.rs` + profile 双保险，
   生产 CI 应再加一条显式断言，防止 workspace 依赖或自定义 target 反向覆盖。
2. **`catch_unwind` 接不住的情况**：栈溢出、`abort`/`SIGABRT`、FFI 调进 C 后
   C 侧自身崩溃，都不走 Rust 恐慌机制。需在宿主侧配合进程隔离（独立 worker 进程）
   或崩溃监控，不能只靠 Rust 边界。
3. **回调方向的对称防护**：若 Rust 插件会反向调用宿主的 C 回调，宿主回调若内部
   `longjmp` / 抛 C++ 异常穿过 Rust 帧同样是 UB，需要在回调包装层对称处理。
4. **fuzz 常态化**：把 `parse_packet` 接入 cargo-fuzz，把畸形包拒绝路径做成
   持续回归，而不是只靠固定用例。
5. **中毒后的运维流程**：定义会话隔离后的告警、引流、自动/手动恢复策略，
   以及全局中毒时的进程安全重启（配合连接优雅迁移）。
6. **恐慌可观测性接入**：`mfp_panic_count` / 环形缓冲应对接到监控系统与限流日志，
   防止恶意畸形包制造恐慌风暴刷爆日志（钩子本身已对消息长度有界）。
