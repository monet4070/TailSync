# TailSync 文档索引

发布仓库保留可复核的验收结论和测试方法。包含真实设备标识、端点或本机路径的原始网络与音频追踪不作为发布附件。

本文档集已按 2.3.2 发布分支（`codex/unified-2026-12-01`）复核。版本、协议和数据库 schema
以仓库根目录英文版 `README.md`、中文版 `README.zh-CN.md` 与代码常量为准。

2.3.2 的发布范围、安全依赖更新、验证记录和尚未覆盖的真机验收边界见
[`RELEASE-NOTES-v2.3.2.md`](RELEASE-NOTES-v2.3.2.md) 与 [`RELEASE.md`](RELEASE.md)；
CI 与发布校验门禁（含双端打包、Windows/site 前端、RustSec 三份清单与发布恢复脚本）由
`.github/workflows/ci.yml` 与 `.github/workflows/release.yml` 统一执行。

## 当前规格

| 文档 | 用途 |
|---|---|
| [`../README.md`](../README.md) | 默认英文版：产品能力、平台支持、架构概览、构建入口与当前限制 |
| [`../README.zh-CN.md`](../README.zh-CN.md) | 简体中文版：与英文版对应的项目说明 |
| [`../CONTEXT.md`](../CONTEXT.md) | 领域词汇、模块边界、跨平台契约与开发门禁 |
| [`USER_GUIDE.zh-CN.md`](USER_GUIDE.zh-CN.md) | 面向使用者的安装、配对、同步、历史、预览与排障说明 |
| [`features/onboarding.md`](features/onboarding.md) | 双端新手引导、共享内容、入口与本机进度 |
| [`features/resumable-file-transfer.md`](features/resumable-file-transfer.md) | 文件批次跨重启续传、持久状态、提交边界与验收矩阵 |
| [`features/remote-iroh-pairing.md`](features/remote-iroh-pairing.md) | 无自建服务器的 `tailsync://` Iroh 远程配对、链接安全边界与验收矩阵 |
| [`features/favorites-long-press.md`](features/favorites-long-press.md) | 长按收藏动画、选中态和删除权限 |
| [`features/history-preview.md`](features/history-preview.md) | 独立预览窗口的交互、格式支持与安全边界 |
| [`features/lazy-clipboard.md`](features/lazy-clipboard.md) | Windows 按需接收、Mac 发送、提前读取与实测方法 |
| [`features/composite-clipboard.md`](features/composite-clipboard.md) | 图文复合剪贴板的目标语义、支持范围、启用条件、结果状态、来源去重、迁移回退与验证要求 |
| [`THEMING.md`](THEMING.md) | Theme V2 包格式、安装、迁移和安全要求 |
| [`DEPENDENCIES.md`](DEPENDENCIES.md) | 安全更新、季度依赖维护和三份 lockfile 策略 |
| [`RELEASE.md`](RELEASE.md) | Community / Trusted 发布、签名和迁移操作手册 |

架构决策位于 [`adr/`](adr/)；已接受且已经落地的 ADR 仍是当前约束，不是待办计划。

## 优化计划

- [快速启动、显示切换静音与紧凑菜单 · 2026-11-08](audio/FAST-START-SMOOTH-DISPLAY-2026-11-08.md)：双方协商的 1 秒短测、旧版本回退、显示切换主动静音及 180 pt 菜单；含启动耗时对照与实测边界。

- [Mac 合盖／切屏断开修复 · 2026-11-08](audio/MAC-DISPLAY-RECOVERY-2026-11-08.md)：采集队列误判和旧端点关闭顺序的可复现修复、安装与物理验收边界。

- [Iroh 冷启动握手预算修正 · 2026-11-08](audio/COLD-HANDSHAKE-FIX-2026-11-08.md)：复现并修正 QUIC 3 秒内部计时抢先于应用 12 秒期限的问题，增加建连子阶段证据，说明双端更新与验证边界。

- [Mac→Windows 握手超时排查 · 2026-11-08](audio/MAC-SEND-TIMEOUT-2026-11-08.md)：历史故障定位、双向无声音建连对照及正式入口恢复记录；底层原因未证实，未改网络配置或超时参数。

- [音频故障诊断与实时状态 · 2026-11-08](audio/INCIDENT-DIAGNOSTICS-2026-11-08.md)：默认报告、重连后导出、两端关联、存储与隐私边界，以及实时网络数据显示和控件可见性修正。

- [音频引擎执行计划 · 2026-11-07](audio/ENGINE-EXECUTION-PLAN-2026-11-07.md)：源码与一手资料深入复核、48 组复跑和 Opus 离线探针；细化 13 项首轮任务的收益、三点工作量、四批交付、验收与条件性后续投入；A 已交付，B 软件／测量工具与 C 固定实验模式已推进，D 现场测量待硬件。

- [音频任务当前进度](audio/PROGRESS-2026-11-07.md)：A–D 的交付／现场边界与 [Y1 Windows 播放事件通知对照](audio/Y1-WASAPI-2026-11-07.md)；循环次数下降、CPU 未证实改善，保留隔离原型。

- [A 批：基线与诊断](audio/BATCH-A-2026-11-07.md)、[B 批：闭环与测量准备](audio/BATCH-B-2026-11-07.md)、[C 批：固定实验模式](audio/BATCH-C-2026-11-07.md)、[D 批：自动预验证与现场准备](audio/BATCH-D-2026-11-07.md)：软件证据、完整实验包与待人工验收范围分别记录，共同采样和听感结论保持开放。

- [音频引擎提升计划 · 2026-11-07](audio/ENGINE-IMPROVEMENT-PLAN-2026-11-07.md)：衔接产品总计划的基线、诊断与声音模式，细化调度优化、自适应、码率／抗丢包及 AOO 对照的进入条件、验收与回退；方案已完成，实施待开始。

- [产品体验与工程交付提升计划 · 2026-11-07](PRODUCT-IMPROVEMENT-PLAN-2026-11-07.md)：交付与版本识别、音频诊断、结构化错误、功能权限、自动选路、声音模式及输出切换的分批实施方案；包含依赖、验收、兼容与回退要求，状态为待实施。

- [系统声音接力 MVP · 2026-11-06](audio/MVP.md)：独立音频 worker、原生 I/O、Opus、Quinn、安全授权与两端原生入口；本机证据和双设备验收分别记录。
- [Windows 第三方应用图片链路执行方案 · 2026-11-05](WINDOWS-THIRD-PARTY-IMAGE-EXECUTION-PLAN-2026-11-05.md)：待执行；包含 Win32/OLE 边界、隐私门禁、最小 CNA1/DIB 派生、来源回声回归、分任务验收与首轮交接提示词。
- [ADR-010：按需延迟剪贴板](adr/ADR-010-lazy-clipboard.md)：v5 能力协商、混合延迟策略（`<= 64 KiB` 纯文本急切推送，大文本/图片/兼容富文本按需拉取）与 Windows 延迟渲染。
- [历史记录数字取用与左右翻页 · 2026-10-30](features/history-number-shortcuts.md)：已完成双端源码改动；呼出聚焦条目、`f` 进入搜索，仅条目焦点下启用每页前六条数字取用和左右翻页；自动检查与原生验收缺口见[实施记录](acceptance/history-number-shortcuts-2026-10-30.md)。
- [网页图文同步本机验收 · 2026-10-29](acceptance/web-article-sync-2026-10-29.md)：WebKit 选区与 AppKit 原生消费验证、HTML／RTF 竞争修复、自动化回归及双设备缺口。
- [首次发布前获取网页图片 · 2026-10-29](adr/ADR-008-first-publish-network-images.md)：沿用网络图片设置，在事件冻结前有界获取公开 PNG／JPEG／静态 WebP；原件保留，首发与后续补图使用固定摘要和正确节点绑定。
- [网页图文同步优先级 · 2026-10-29](adr/ADR-007-web-article-sync.md)：用户确认正文、图片及图文位置为核心；共用可用副本选择，首次公开图片获取见 ADR-008，双设备验收仍待完成。
- [通知审查与改造方案 · 2026-10-23](NOTIFICATION-REVIEW-AND-DESIGN-2026-10-23.md)：N1a 默认脱敏、本地化与 passive/active 已完成源码实施；其余聚合、前台交接、点击定位、错误保留和共享事件仍为后续设计。
- [通知隐私与网页图片修复 · 2026-10-23](acceptance/notification-privacy-and-browser-image-2026-10-23.md)：已保存 PNG 的预览/回溯、错误分类、边界处理、验证结果及原生验收缺口。
- [COMPOSITE-CLIPBOARD-IMPROVEMENT-EXECUTION-2026-10-06.md](COMPOSITE-CLIPBOARD-IMPROVEMENT-EXECUTION-2026-10-06.md)：逐项实施与暂停汇报台账；S0 基线、五类真实接缝复现、现场待验证条件及后续任务。
- [COMPOSITE-CLIPBOARD-IMPROVEMENT-CODE-REVIEW-2026-10-06.md](COMPOSITE-CLIPBOARD-IMPROVEMENT-CODE-REVIEW-2026-10-06.md)：已完成阶段（O11/O01/O02/O06）的只读实现复核：优雅性、测试冗余、死代码与修改效果；仅提建议，不改代码。
- [COMPOSITE-CLIPBOARD-REVIEW-VERIFICATION-FIXES-2026-10-06.md](COMPOSITE-CLIPBOARD-REVIEW-VERIFICATION-FIXES-2026-10-06.md)：核实最新审查发现，记录误判更正、DeepSeek/high 修复范围与主代理复验。
- [COMPOSITE-CLIPBOARD-O04-RESOURCE-ARCHIVE-2026-10-06.md](COMPOSITE-CLIPBOARD-O04-RESOURCE-ARCHIVE-2026-10-06.md)：DeepSeek/high 与主代理二次补修的公开 PNG 归档、Manifest 3、完整 CAS、网络安全与分层验收。
- [COMPOSITE-CLIPBOARD-O05-SOURCE-CONTEXT-2026-10-06.md](COMPOSITE-CLIPBOARD-O05-SOURCE-CONTEXT-2026-10-06.md)：DeepSeek/high 交接、六项独立 RED 与二次补修；可选同源静态 PNG 文件桥、Manifest 4、授权生命周期及 UNKNOWN 边界。
- [ADR-005：原件身份与版本兼容](adr/ADR-005-composite-content-identity.md)：O11 的内容域、去重资格、旧 hash/重试保全、schema/IPC/契约及回退；含 O11-D2、O01/O02/O06/O10 的生产接线与证据边界。
- [COMPOSITE-CLIPBOARD-FEEDBACK-AND-RESEARCH-2026-10-06.md](COMPOSITE-CLIPBOARD-FEEDBACK-AND-RESEARCH-2026-10-06.md)：六项用户反馈、两份调研、当前代码差距与十二项优化方向；区分待复现现象、代码事实和产品偏好。
- [COMPOSITE-CLIPBOARD-IMPROVEMENT-PLAN-2026-10-06.md](COMPOSITE-CLIPBOARD-IMPROVEMENT-PLAN-2026-10-06.md)：对应十八项反馈/优化方向的方案、依赖和验收用例；O04／O05 可选文件桥的本机部分完成；真实浏览器／GUI／设备门禁仍开放。
- [COMPOSITE-CLIPBOARD-USER-FEEDBACK.md](COMPOSITE-CLIPBOARD-USER-FEEDBACK.md)：用户间断反馈的原始记录及合理性评估。
- [`OPTIMIZATION-PLAN-2026-09-05.md`](OPTIMIZATION-PLAN-2026-09-05.md)：系统设计与工程流程优化方案，包含目标架构、工作包、依赖、验收和回滚边界。
- [`OPTIMIZATION-IMPLEMENTATION-STATUS-2026-09-06.md`](OPTIMIZATION-IMPLEMENTATION-STATUS-2026-09-06.md)：按工作包记录当前实现、已执行门禁和仍需真机/发布环境完成的验收；不能用本地 probe 结果代替真实双系统证据。

## 审计与历史记录

- [技术栈与架构审查 · 2026-10-22](ARCHITECTURE-REVIEW-2026-10-22.md)：当前分层、用户入口、双端新手引导及本机验证边界。

以下文档保留问题发现、证据和决策过程。它们带有日期，正文中的旧行号、旧风险和“待修”描述
只代表当时快照；判断当前状态时先看文件顶部的状态说明和当前规格：

- [`CODE-REVIEW-2026-08-28.md`](CODE-REVIEW-2026-08-28.md)
- [`CODE-REVIEW-2026-08-30.md`](CODE-REVIEW-2026-08-30.md)
- [`SECURITY-AUDIT-2026-08.md`](SECURITY-AUDIT-2026-08.md)
- [`HANDOFF-2026-08-28.md`](HANDOFF-2026-08-28.md)
- [`COMPOSITE-CLIPBOARD-ACCEPTANCE-REVIEW-2026-10-04.md`](COMPOSITE-CLIPBOARD-ACCEPTANCE-REVIEW-2026-10-04.md)：
  图文复合剪贴板候选的验收评审（未提交工作树，基线 `f719d58`）。结论为**当前不可发布**，含 1 个已复现的
  默认构建阻断项、不可逆 v12 迁移的范围问题、一族静默丢失路径，以及三条架构接缝的根因分析。该审查保留当时状态；当前修复与证据见下方 R1–R5 补修记录。
- [`COMPOSITE-CLIPBOARD-REPAIR-EXECUTION-PLAN-2026-10-04.md`](COMPOSITE-CLIPBOARD-REPAIR-EXECUTION-PLAN-2026-10-04.md)：
  修复执行方案（R0—R7 阶段门槛、K1—K10 契约、T01—T30 故障回归、命令门禁与停止条件）。
  R1—R6 已完成本地验证并封存；R7 本机子场景已部分执行，候选仍为 NO-GO。
  当前结果见下方单 Mac 验收报告，不能从本地通过推导完整设备验收通过。

## 架构决策

- [ADR-006：网页单图的独立 PNG 替代](adr/ADR-006-browser-image-alternative.md)：预览、回溯与实时接收的受限选择规则；扩展 K6 的不完整发布语义，保持原件、claim 与不可重复副作用约束。
- [`adr/ADR-004-composite-clipboard-contracts.md`](adr/ADR-004-composite-clipboard-contracts.md)：
  冻结复合剪贴板的十条契约（K1—K10）、确立 ClipboardCoordinator/异步 ClipboardPort、
  EffectJournal 与 MigrationPolicy 三个深边界，并冻结支持范围。ADR-001—003 仍有效。

## 维护规则

- 用户可见行为变化：同步更新 `README.md`、`README.zh-CN.md`、用户指南和对应 `features/` 规格。
- 跨平台业务不变量变化：同步更新 `CONTEXT.md` 和对应 ADR。
- 发布、依赖或安全策略变化：更新对应手册，并保留验证命令和 Go/No-Go 条件。
- `windows/native-ui/` 包含 Windows WPF 客户端，Community Release 提供完整的便携 ZIP；`windows/preview-demos/` 保持独立，不打入正式包。Tauri 安装版继续使用 `windows/dist/` 前端及签名更新通道。
- 产品版本变化：使用 `node scripts/bump-version.mjs <version>`，不要手工只改一个文件。
- 历史报告不删除旧证据；在顶部追加当前裁决或指向取代它的规格。

- [`COMPOSITE-CLIPBOARD-R1-R5-FOLLOWUP.md`](COMPOSITE-CLIPBOARD-R1-R5-FOLLOWUP.md)：
  2026-10-05 补修清单、当前源码指纹、完整本地门禁和 R6 设备验收边界。
- [`COMPOSITE-CLIPBOARD-R6-VERIFICATION.md`](COMPOSITE-CLIPBOARD-R6-VERIFICATION.md)：
  R6 本地验收（当前 44 个必需命令、六项工作、台账映射、独立版本表）；结论 LOCAL_COMPLETE，
  Windows 原生/完整 App/目标 App/双设备仍 UNKNOWN，发布 NO-GO。
- [`COMPOSITE-CLIPBOARD-R7-ACCEPTANCE.md`](COMPOSITE-CLIPBOARD-R7-ACCEPTANCE.md)：
  R7 实机与双设备验收的执行方式、门禁清单与"无证据不得判 PASS"的规则。

- [COMPOSITE-CLIPBOARD-ACCEPTANCE-FOLLOWUP-2026-10-05.md](COMPOSITE-CLIPBOARD-ACCEPTANCE-FOLLOWUP-2026-10-05.md)：验收复核与证据工具修复。
- [COMPOSITE-CLIPBOARD-SINGLE-MAC-ACCEPTANCE-2026-10-05.md](COMPOSITE-CLIPBOARD-SINGLE-MAC-ACCEPTANCE-2026-10-05.md)：当前单 Mac 原生验收、产品修复、证据范围与未完成条件。

- [COMPOSITE-CLIPBOARD-NATIVE-FOLLOWUP-2026-10-05.md](COMPOSITE-CLIPBOARD-NATIVE-FOLLOWUP-2026-10-05.md)：真实 delayed provider、通知测量、旧 GUI 与签名身份限制。
- [COMPOSITE-CLIPBOARD-PERF-FOLLOWUP-2026-10-05.md](COMPOSITE-CLIPBOARD-PERF-FOLLOWUP-2026-10-05.md)：实际 cache、50/250 ms timer、PUBLISH 串行等待与主代理独立复算。

- [加密磁盘发送缓存与采集隔离](adr/ADR-009-encrypted-clipboard-outbox.md)：发送正文、重试缓存落盘，队列背压与本地历史分离。
- [按需延迟剪贴板（Lazy Clipboard）](adr/ADR-010-lazy-clipboard.md)：小文本直推，大文本、图片和兼容的富文本可先发 Offer，在粘贴时按需拉取；文件批次保留 24 小时断点续传。
