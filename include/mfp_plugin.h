/*
 * mfp_plugin.h —— 媒体转发 Rust 插件的 C 宿主接口。
 *
 * 契约要点：
 * - 所有函数返回 int32 状态码，0 成功、负值失败（见枚举）；
 * - 恐慌永远不会穿过 mfp_process 这类 extern "C" 接口，最坏情况是返回
 *   MFP_ERR_PANICKED，宿主进程不会因此退出；
 * - 宿主负责管理 input/out 缓冲的生命周期，调用期间必须有效且不重叠；
 * - mfp_process_unwind 使用 C-unwind ABI，仅链接支持展开的宿主，纯 C 勿用。
 */
#ifndef MFP_PLUGIN_H
#define MFP_PLUGIN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MFP_OK 0
#define MFP_ERR_INTERNAL (-1)
#define MFP_ERR_INVALID_ARG (-2)
#define MFP_ERR_NO_SESSION (-3)
#define MFP_ERR_MALFORMED (-4)
#define MFP_ERR_BUFFER_TOO_SMALL (-5)
#define MFP_ERR_PANICKED (-6)
#define MFP_ERR_POISONED (-7)

/* 恐慌环形缓冲单条记录，字段均 NUL 结尾，与 Rust 侧 PanicRecordC 同构。 */
#define MFP_PANIC_MSG_LEN 256
#define MFP_PANIC_FILE_LEN 128

typedef struct mfp_panic_record {
    uint64_t seq;
    uint32_t line;
    uint32_t _reserved;
    char msg[MFP_PANIC_MSG_LEN];
    char file[MFP_PANIC_FILE_LEN];
} mfp_panic_record_t;

/* 安装零分配恐慌钩子，幂等。 */
int32_t mfp_init(void);

/* 会话生命周期。create 返回 0 表示失败，有效 id 从 1 起。 */
uint64_t mfp_session_create(void);
int32_t mfp_session_destroy(uint64_t session_id);
int32_t mfp_session_health(uint64_t session_id);
int32_t mfp_session_recover(uint64_t session_id);

/*
 * 处理一个码流包。
 * input/input_len   只读输入；out/out_cap 可写输出缓冲；
 * written 可为 NULL，非空时回填实际写入字节数。
 */
int32_t mfp_process(uint64_t session_id,
                    const uint8_t *input, size_t input_len,
                    uint8_t *out, size_t out_cap,
                    size_t *written);

/*
 * C-unwind ABI 版本：仅用于支持展开的宿主。默认仍吞掉恐慌返回错误码，
 * 只有 Rust 侧白名单的致命恐慌才会跨边界展开。
 */
int32_t mfp_process_unwind(uint64_t session_id,
                           const uint8_t *input, size_t input_len,
                           uint8_t *out, size_t out_cap,
                           size_t *written);

/* 恐慌可观测性。 */
int32_t mfp_panic_records(mfp_panic_record_t *out, size_t cap);
int32_t mfp_panic_records_clear(void);
uint64_t mfp_panic_count(void);
const char *mfp_status_str(int32_t code);

/*
 * 故障注入（仅 fault-injection 构建存在）。
 * after=0 关闭；after=N 表示之后第 N 次无防护处理触发恐慌。
 */
int32_t mfp_debug_inject_after(uint64_t after);
int32_t mfp_debug_process_unguarded(uint64_t session_id,
                                    const uint8_t *input, size_t input_len,
                                    uint8_t *out, size_t out_cap,
                                    size_t *written);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* MFP_PLUGIN_H */
