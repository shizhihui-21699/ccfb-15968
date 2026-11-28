#!/usr/bin/env bash
# 构建并运行 C 宿主 + Rust 插件的端到端演示。
# 需要先以 fault-injection 特性构建 cdylib，才能演示恐慌注入场景。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "==> 构建 Rust cdylib（fault-injection 特性）"
cargo build --features fault-injection

LIB_DIR="$ROOT/target/debug"
# macOS 动态库名 libmfp_plugin.dylib；Linux 为 libmfp_plugin.so
case "$(uname -s)" in
  Darwin) LIB_EXT="dylib" ;;
  Linux)  LIB_EXT="so" ;;
  *) echo "unsupported OS" >&2; exit 1 ;;
esac
LIB="$LIB_DIR/libmfp_plugin.$LIB_EXT"

echo "==> 编译 C 宿主"
cc -std=c11 -Wall -Wextra -I"$ROOT/include" \
   "$ROOT/host/host_demo.c" -o "$ROOT/target/host_demo" \
   -L"$LIB_DIR" -lmfp_plugin \
   -Wl,-rpath,"$LIB_DIR"

echo "==> 运行（观察畸形包与注入恐慌均未杀死宿主进程）"
"$ROOT/target/host_demo"
