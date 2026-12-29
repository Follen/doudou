---
name: doudou
description: 通过本地 Chrome Profile (Rust CDP) 读取抖音群聊、私聊、图片、系统事件、用户、视频、合集、评论与直播开播监控，并执行经确认的视频发布、合集编辑、协议与页面写操作。适用于登录接管、无头扫码/短信登录、聊天与直播开播实时监听与采集、创作者视频与合集管理、多 Profile 管理、经确认写入和运行时诊断。
---

# Doudou

`doudou` 是自解释 CLI，不靠文档背参数。查命令、参数、工作流与错误码直接问 CLI：

```bash
doudou                          # 总览核心模块、安全契约与快捷示例
doudou cli tree                 # 一览全部子命令与读写属性（支持 --filter write / --json）
doudou cli search <query>       # 按中英文意图检索命令、参数与错误码
doudou cli schema [command]     # 输出机器可读 JSON Schema（含参数分组、工作流与回查命令）
doudou cli errors [query]       # 查阅稳定错误码手册与恢复建议
doudou <command> -h
```

## 必须遵守的约束

1. **执行顺序**：先 `doudou doctor`（`status=ok` 再继续），再 `doudou profile list` 复用已登录且空闲的 Profile；不要并行抢占同一 Profile。
2. **无头与远程登录**：云主机、容器或远程环境优先在本地正常网络节点运行 `doudou`，或先本地登录再用 `doudou session auth export` / `import` 迁移（若机房 IP 已被风控打标，导 Cookie 后仍可能触发 `KICK`，需改走本机节点或通过 `--chrome-flags` 使用正常出口代理）。本地或需无头扫码时后台运行无头登录以保活浏览器并自动回调，按宿主能力展示二维码（HTML 倒计时卡片 / 本地图片 / 终端字符码）。遇到 `AUTH_QR_REJECTED`（如 `4031`）时立即停止扫码和 Xvfb 重试；遇到滑块或 Passkey 按原错误码中止。
3. **两阶段写入**：写操作先生成预览，经用户明确确认后再执行一次；遇到 `WRITE_RESULT_UNKNOWN` 先只读核对，禁止自动重试。
4. **隐私与输出**：stdout 为 NDJSON，只投影必要字段；严禁在日志或回复中暴露 Cookie、token、手机号、短信验证码、`sec_uid` 或未要求的聊天正文。
5. **原样信错误**：按 CLI 返回的原始错误码处理，不臆造或静默绕过。
