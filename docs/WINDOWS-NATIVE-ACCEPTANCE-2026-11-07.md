# Windows 五项修复实机验收（2026-11-07）

已通过 SSH 连接 Windows 11 x64 `test-windows`（Tailscale `198.51.100.20`），完成原生构建、桌面控件／IPC 检查及真实系统剪贴板与 Mac→Windows 传输验收。验收从 11 月 6 日晚开始，完成于 11 月 7 日。

## 五项结果

| 问题 | 实机验证与结果 |
|---|---|
| 普通历史／文件恢复失败 | 调用候选包实际 `NativeHistoryClient.RestoreEntryAsync`，经过认证命名管道与真实后台恢复普通旧文本和文件；Windows 剪贴板文本与测试文本一致，原生 `CF_HDROP` 包含恢复文件，文件字节与原始夹具一致。通过。 |
| 回执耗尽 | 关闭同步，交替进行 150 次真实 WPF 历史恢复与新的本地复制；第 150 次之后仍可继续恢复。初次实测确实在第 128 次触及旧上限，本轮补修后通过。 |
| 临时接收压力被永久丢弃 | Mac 通过 Tailscale、真实 TCP/Noise 向 Windows 候选后台开始分块传输，再以同一认证身份开启第二条连接；接收端真实装配预算返回临时压力，生产 `deliver_pending_frame` 判为可重试。资源释放后使用同一个 `PendingFrame`、同一个事件身份重试，最终 `Applied`，Windows 剪贴板内容正确。通过。 |
| helper 丢回执无法恢复 | 在独立诊断目录用代理执行真实 helper 写入，丢弃该次回执，并故意让第一次立即回读失败。原请求正确报告未知结果，随后一次 WPF 恢复在同一后台中成功，持久化 intent 恢复为无 active 项。未重启后台。通过。 |
| 空闲后首包被判覆盖 | Mac 建立真实连接后，Windows 再本地复制，等待监视器处理，然后发送两个新事件。两次第一次发送都收到 `Applied`。另用三块传输在首块后执行 Windows 本地复制，最终 ACK 为 `Superseded`，本地新内容保持不变。通过。 |

诊断故障代理仅存在于 `native-candidate/`。交付目录 `candidate/` 和桌面包均使用真实 `tailsync-clipboard-helper.exe`，哈希与代理不同。测试发送方使用临时身份；Windows 后台使用独立数据、密钥、设置与历史，不改生产配对信息。测试前短暂停止旧 Windows 实例，测试结束恢复原剪贴板。测试内容为合成文本、文件及图片，没有采集用户剪贴板内容用于报告。

## 实测触发的补修

`75502f6` 中的回执修复由捕获／分类路径标记过期回执，实际恢复入口仍可能在监视器未处理观察时积累未消费回执。补修在持有发布锁、尚未登记新 intent 时读取当前原生版本，并调用共享 `OriginTracker::observe_revision`，释放已完成且被更新版本取代的回执容量；未解决 intent 不因版本变化而失效。

同一入口还会对之前已退出的 helper 再尝试稳定回读及恢复。仍须证明进程已终止，且回读版本在终止检查后仍是当前版本；恢复边界保持未知结果，不能假称发布成功。监视器里的非阻塞恢复路径继续保留。

增加了捕获暂停时连续 256 次发布的单元回归。Windows 原生压力验收先复现遗漏，再对重建后的候选包重跑通过。两处补修源码为 `shared/platform-clipboard-composite.rs` 与 `shared/rust-core/src/composite/origin.rs`，其余原有音频工作保持原样。

## 原生检查

| 检查 | 结果 |
|---|---|
| Windows core 单元测试（最终补修） | 1032 项通过，3 项原有跳过 |
| Windows runtime 单元测试 | 94 项通过，1 项原有跳过 |
| Windows core/runtime 集成及 doc tests | 完整命令退出 0，原始 4 项复现通过 |
| Windows 平台桌面测试 | 207 项通过，4 项原有跳过 |
| Native presentation checks | 33 项通过 |
| WPF 实际控件 smoke | 19 项通过 |
| WPF→真实后台集成 | 145 项断言通过，含恢复参数映射断言 |
| 原生命名管道检查 | 180 项断言通过 |
| 后台所有者生命周期 | 3 项通过 |
| 交互桌面原生剪贴板／双机脚本 | 报告通过、322 条检查记录；其中包含循环与解码检查，不视为 322 个独立功能 |
| Windows Release 后台、helper、audio worker、WPF 发布 | 均构建成功；helper protocol 3 与 audio protocol 2 自检通过 |
| Mac 补修回归及严格 Clippy | core/runtime 完整测试通过，平台恢复测试通过，all-targets `-D warnings` 通过 |

可见窗口与退出生命周期检查必须在当前交互桌面运行。SSH 的 Session 0 曾导致窗口可见性与退出等待检查失败，切到 Session 1 后完整通过；保留了原始失败日志，没有跳过断言。首次源码传输未包含被 Git 忽略的 Web frontend 构建输出，补入本机从同一源码构建的 `windows/dist` 后完成 Tauri 原生编译。另有测试脚本配置／编码和分块夹具尺寸问题，修正后重跑，相关日志保留。

## 交付与证据

桌面便携包：`C:\Users\local-user\Desktop\TailSync-Daily-Fixes-20261107\TailSync.Wpf.exe`。包内保留 .NET 运行时、预览依赖、真实 helper、audio worker 和许可证。`BUILD-INFO.json` 标记源码及二进制指纹。旧包单独保留。

证据目录：`artifacts/audio-mvp/windows-native-acceptance-20261106-232905/`。

- `source-manifest.json`：基于 `75502f6` 与既有音频工作快照的 1696 文件原始指纹。
- `final-source-manifest.json`、`followup.patch`：原生实测后两处补修及最终源码指纹。
- `native-acceptance.json`、`mac-events.json`：最终真实剪贴板／跨机行为与 ACK。
- `qa/`、`orchestrate.py`、`run-native.ps1`：可审查的验收工具与故障注入。工具不进入交付包。
- `windows-evidence/`：Windows 编译、单元测试、桌面与 IPC 原始结果、最终包哈希。
- `result.json`：最终结果、提交、部署位置及清理记录。

本轮覆盖上述五项剪贴板问题的 Windows 实机验收；未把这次结果计作声音接力长稳、Windows 音频输出切换或所有应用富剪贴板兼容性验收。
