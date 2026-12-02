# 按需剪贴板（Lazy Clipboard）

在两端的 **设置 → 通用** 启用剪贴板同步和按需延迟同步，确认设备已配对且在线。符合条件时，发送端只发轻量的可用通知；Windows 第一次真正读取格式正文时才回连拉取，成功后才把内容记入 TailSync 历史。

| 场景 | 同步方式 |
| --- | --- |
| 向 Windows 发送图片、超过 64 KiB 的 UTF-8 纯文本或兼容图文内容 | Windows helper 支持且回程可用时按需拉取；否则回退直推 |
| 向 Mac 发送，或纯文本不超过 64 KiB | 直推 |
| 依赖外部图片、归档补更、HTML 加 RTF 或 RTFD 的复合内容 | 直推 |
| 在 Finder、资源管理器中复制文件（包括图片文件） | 文件传输与 24 小时断点续传 |

## 怎么确认正在按需拉取

1. 在 Windows 先打开 TailSync 历史和画图；暂时退出会读取系统剪贴板的其他工具。
2. 在 Mac 截一张新图到剪贴板（`Control + Shift + Command + 4`）。等 10 秒，不要在两端复制其他内容，也不要用剪贴板查看器读正文。此时截图不应出现在 Windows 的 TailSync 历史。
3. 在画图按 `Ctrl+V`。图片可粘贴后，TailSync 历史才新增这一项。用新图重试前也可关闭 Windows 的按需开关，以“粘贴前即出现”的直推作对照。

按需等待的是**首次读取**，不一定是手动粘贴。如果第三方程序抢先读，历史也会提前新增。Windows 的延迟注册标记可让系统剪贴板历史跳过该条目，但不能阻止第三方读取。首次读取请在 5 分钟内完成；如果源端退出、断线或内容过期，请恢复连接后重新复制。

排查时记录时间、方向和内容类型。Windows 日志中的 `Registered lazy clipboard offer` 表示延迟注册成功；不能用 Mac 端的通用 `delivery completed` 一行断定走了直推。WPF 可用 `TailSync.Backend.exe --tailsync-clipboard-helper-check` 检查 `healthy` 和 `lazy_register_capable`。详见[诊断说明](../diagnostics.md)和 [ADR-010](../adr/ADR-010-lazy-clipboard.md)。
