/*
 * host_demo.c —— 模拟 C 写的媒体转发宿主加载 Rust 插件。
 *
 * 演示顺序：
 * 1. 正常包处理成功；
 * 2. 畸形包返回 MFP_ERR_MALFORMED，宿主继续运行；
 * 3. （fault-injection 构建）注入恐慌，边界返回 MFP_ERR_PANICKED，
 *    宿主进程不退出，后续正常包仍可处理；
 * 4. 读取恐慌环形缓冲与累计计数，证明可观测性可用。
 */
#include <stdio.h>
#include <string.h>
#include <stdint.h>

#include "mfp_plugin.h"

static void put_u32be(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v >> 24); p[1] = (uint8_t)(v >> 16);
    p[2] = (uint8_t)(v >> 8);  p[3] = (uint8_t)v;
}
static void put_u16be(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v >> 8); p[1] = (uint8_t)v;
}

/* 魔数 "MFP1" = 0x4D465031 */
#define MAGIC 0x4D465031u

static size_t build_packet(uint8_t *buf, uint16_t flags,
                           const uint8_t *payload, size_t plen) {
    put_u32be(buf, MAGIC);
    put_u16be(buf + 4, flags);
    put_u16be(buf + 6, (uint16_t)plen);
    if (plen) memcpy(buf + 8, payload, plen);
    return 8 + plen;
}

static void dump_panics(void) {
    mfp_panic_record_t recs[8];
    int32_t n = mfp_panic_records(recs, 8);
    printf("[host] panic_count=%llu, ring returned=%d\n",
           (unsigned long long)mfp_panic_count(), (int)n);
    for (int32_t i = 0; i < n; ++i) {
        printf("[host]   seq=%llu %s:%u msg=%s\n",
               (unsigned long long)recs[i].seq,
               recs[i].file, recs[i].line, recs[i].msg);
    }
}

int main(void) {
    if (mfp_init() != MFP_OK) {
        fprintf(stderr, "mfp_init failed\n");
        return 1;
    }
    uint64_t sid = mfp_session_create();
    if (sid == 0) { fprintf(stderr, "create session failed\n"); return 1; }
    printf("[host] session=%llu created\n", (unsigned long long)sid);

    uint8_t in[256], out[256];
    size_t in_len = 0, written = 0;
    int32_t rc;

    /* 1. 正常包 */
    uint8_t payload[] = {0xDE, 0xAD, 0xBE, 0xEF};
    in_len = build_packet(in, 0x10, payload, sizeof payload);
    rc = mfp_process(sid, in, in_len, out, sizeof out, &written);
    printf("[host] normal packet rc=%d (%s), written=%zu\n",
           rc, mfp_status_str(rc), written);

    /* 2. 畸形包：长度字段撒谎 */
    in_len = build_packet(in, 0, payload, sizeof payload);
    in[7] = 200;
    rc = mfp_process(sid, in, in_len, out, sizeof out, &written);
    printf("[host] malformed packet rc=%d (%s), process still alive\n",
           rc, mfp_status_str(rc));

    /* 3. 故障注入：让遗留无防护路径恐慌 */
    rc = mfp_debug_inject_after(1);
    if (rc == MFP_OK) {
        in_len = build_packet(in, 0, payload, sizeof payload);
        rc = mfp_debug_process_unguarded(sid, in, in_len, out, sizeof out, &written);
        printf("[host] injected fault rc=%d (%s), HOST PROCESS SURVIVED\n",
               rc, mfp_status_str(rc));

        /* 恐慌后再发一个正常包：会话要么健康可服务，要么被隔离，绝不崩溃 */
        mfp_debug_inject_after(0);
        in_len = build_packet(in, 0, payload, sizeof payload);
        rc = mfp_process(sid, in, in_len, out, sizeof out, &written);
        printf("[host] post-panic normal packet rc=%d (%s)\n",
               rc, mfp_status_str(rc));
        printf("[host] session health=%d (%s)\n",
               mfp_session_health(sid),
               mfp_status_str(mfp_session_health(sid)));
    } else {
        printf("[host] fault-injection not compiled in, skip scenario 3 (rc=%d)\n", rc);
    }

    dump_panics();

    mfp_session_destroy(sid);
    printf("[host] demo finished without any crash — boundary isolation works\n");
    return 0;
}
