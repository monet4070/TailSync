# 音频网络评估与准入（2026-11-06）

用户明确批准评估全部现有连接方式，达标后开放 LAN、Tailscale、Iroh。本次取代原仅物理 LAN 的范围；旧版双机记录仍只证明当时的 LAN 实现。长稳按用户要求另行安排。

## 行为与边界

- 检测入口按全局连接模式筛选已配对、已启用设备的路线。在线和剪贴板控制 RTT 不作为音频通行证。
- `audio_evaluate` 在专用媒体连接上双向发送 500 包，10 ms 间隔、300 字节有效载荷，另有 31 字节回显。LAN/Tailscale 预热 500 ms，Iroh 预热 2 秒；5 秒测量加 750 ms 收尾。总应用载荷约 0.33 MB，不含底层传输头部。
- 双向丢包 ≤1%、连续缺包 ≤20 ms、p95 相对传输抖动 ≤15 ms、p95 DATAGRAM RTT ≤80 ms、相对基线超过 30 ms 的迟到包 ≤1%，且实际选中路线稳定。使用单调时钟、相对最小 transit 的变化，不要求两台机器校时。
- 检测不打开原生音频、不请求音频接收同意、不保存 PCM。随后发送仍需接收端明确同意，并对新媒体连接重新检测；双方报告与批准都到达后，host 才给 worker `Start`。
- 后端强制要求有效检测。结果绑定配对 key、设备名、路线类型及地址、本机接口环境，30 秒有效；换网失效，解绑撤销。缓存最多 64 项。
- 不达标显示具体原因，保留正反向报告。取消、父进程退出和心跳丢失会清理 worker。活动会话的绑定路径或 Iroh 实际选中路径变化会停止；无关接口变化只影响新会话的检测缓存，详见 [误断开修复](FIX-2026-11-06-ROUTE-STABILITY.md)。
- 短测是保守的准入快照，不保证之后网络始终达标。RTT 不是端到端声学延迟，探测吞吐不是可用带宽估算。运行中仍有有界抖动缓冲、PLC 和断流终止保护。

## 传输与兼容

LAN 保留物理接口、同网段私有 IPv4、TTL=1 和禁止 migration。Tailscale 显式绑定本机真实 CGNAT 接口，媒体地址为 tailnet IPv4，TTL=64。Iroh 媒体使用独立临时 endpoint/key，Noise 授权交换 endpoint 身份，可用直连或 N0 官方 HTTPS relay；不读取产品持久身份、不新增端口映射。不暗中回退到其他未检测路线。

新握手能力 `audio_quality_v1` 与 worker IPC 2 必须随完整双端安装包一起升级。新服务停止广告旧 `audio_v1`，旧客户端明确不支持；不变更剪贴板 identity/base、data frame 或数据库 schema。Iroh 复用固定 1.1.0，未升级已有 Iroh/Noq 版本；worker 新依赖的许可证已重新生成。

## 已验证

- 共享 audio 24 项、worker 1 项通过；覆盖丢包、突发、抖动、延迟、非法／不完整报告，以及真实临时 Iroh DATAGRAM 双向探测。
- Core 单元 1032 通过、3 忽略；新旧 JSON 与 capability 协商测试通过。共享 host 3 项通过，包括 route/key/environment/TTL 准入绑定。
- 音频、worker、Mac backend 严格 Clippy 通过；生成契约、跨平台 canonical include、生产 test-support 隔离通过。
- 最后 UI 修改后 Swift 436 项执行、2 跳过、0 失败；WPF self-contained 发布构建通过。
- 同机双进程使用临时 Noise/Iroh 控制身份与真实媒体连接完成评估：双向各 500/500，零丢包，Iroh direct；确认未评估的 `audio_start` 被后端拒绝，未进入 `active` 或 `awaiting_acceptance`。这不等于双机或公网 relay 验收。
- worker IPC 2 生命周期检查通过：prepare 不采集、父进程 EOF 结束、超长 IPC 拒绝、独立强杀退出。

正式 GUI 验收进一步发现并修复了独立 worker 与产品后台的编译 feature 差异：mDNS 为后台启用了 `if-addrs/link-local`，worker 原来没有，导致环境指纹恒不一致。现在 audio crate 显式统一该 feature。新增真实后台→独立 worker 的 IPC 回归，在旧 worker 上准确复现 `audio network environment changed`，新 worker 通过；测试只 prepare socket，不打开音频。网络探测还增加双方报告批准确认，完成测量的 probe worker 等待 host 清理，避免较快端先关闭媒体而使另一端丢失结果。

## 当前校园网双机结果

Mac 为 macOS 27.0.1 / arm64，物理地址 `10.29.185.108`，tailnet 地址 `198.51.100.10`；Windows 11 Home 22631 / x64，物理地址 `192.0.2.20`，tailnet 地址 `198.51.100.20`。管理 SSH 使用 Tailscale；以下每项媒体分别绑定自身测试路线，不能把管理通道当作媒体证明。使用隔离临时身份、相同共享 host、最终 release worker，无诊断身份进入产品包。

| 场景 | 观察 |
|---|---|
| LAN 双向，Mac 发起 | 各 500/500 包，零丢包，p95 RTT 11.85 / 11.67 ms，抖动 4.52 / 3.64 ms，准入通过 |
| LAN 双向，Windows 发起 | 各 500/500 包，零丢包，p95 RTT 12.39 / 13.08 ms，抖动 3.87 / 6.09 ms，准入通过 |
| Tailscale 第一轮 | 零丢包，但一个方向迟到 1.2%，准入拒绝，未采集声音 |
| Tailscale 后续声音连接 | 重新检测通过；Windows→Mac 15 秒实际采集／解码／原生渲染，1388 收包、17 丢失／迟到，解码错误、溢出、欠载均 0，双方正常停止 |
| Tailscale 反向声音连接 | Mac→Windows 15 秒，1490 收包，零丢失／迟到、解码错误、溢出、欠载，双方正常停止 |
| Iroh 第一轮双向 | Iroh direct，各 500/500 包，零丢包，p95 RTT 11.08 / 11.22 ms，抖动 4.43 / 3.29 ms，准入通过 |
| Iroh 后续一轮 | 检测中路径改变，RTT 约 80–83 ms、抖动约 31–54 ms，准入拒绝，未采集声音 |
| Iroh 再次声音连接 | 重新检测通过；Windows→Mac 15 秒，1503 收包、6 丢失／迟到、1 次缓冲溢出／重定位，解码错误及欠载 0，双方正常停止 |
| Iroh 报告握手修复后，Mac→Windows | 预检测和声音连接复测均通过，双向零丢包、RTT 约 11 ms；Windows 进入原生输出，Mac 原生权限／设备初始化 30 秒超时，未完成声音短测。报告被保留，未误归类为网络丢包 |

上述结果均保留在 [evidence/network-qualification](evidence/network-qualification/)，失败样本没有被后续通过覆盖。LAN 首次 Mac 发起收到 `No route to host`，同一时段命令行产品 TCP 端口可达，后续两方向探测都通过；没有足够证据将首次错误归因为校园网隔离。

测试确认三种路线都实际进入双向媒体探测，未经检测的启动被后端拒绝；不达标会阻止后续声音。实际声音阶段仍可能随网络波动出现少量丢包和缓冲调整，因此不把短时通过当作持续质量保证。Iroh 实测成功的是 direct；未独立强制公网 relay，不能宣称公网 relay 已达标。数据报计数和非零渲染样本不代替人工听音或声学延迟测量。

## 交付及剩余验收

两平台 release 后端及 worker 编译完成，worker IPC 2 自检通过；Windows 正式 WPF 候选 12 项原生 smoke 通过，clipboard helper protocol 3 健康。Mac 完整 app 的 Hardened Runtime、entitlement、原生库自检和签名检查由构建脚本完成。

新包在 `artifacts/audio-mvp/network-qualification/`，Windows 完整目录另放在桌面 `TailSync-Network-MVP-Fixed`。两端必须退出旧版后使用完整新包；不能仅替换 IPC 2 worker。原安装和旧运行目录没有覆盖。

## 最终包正式界面验收补记

用户已完成 Mac 钥匙串授权，并在 Windows 打开桌面 Fixed 包。实测进程路径确认双方均为修复版，Mac 点击“重试”后后台和真实配对设备恢复；退出启动引导后执行正式网络检测。

- 未检测时发送按钮禁用，检测期间界面明确显示未采集。
- Tailscale 第一轮因迟到包超标被拒绝，发送保持禁用。
- Iroh direct 检测通过：界面显示零丢包、p95 抖动约 5 ms、RTT 约 12 ms，发送按钮开放。
- 超过 30 秒后，结果显示过期、发送重新禁用；未启动新的声音会话。
- 随后 Iroh 和 Tailscale 复测均因迟到包超标被拒绝；没有降低门槛或绕过检测来强行启动音频。
- 原来的跨进程“网络环境变化”误报未再出现。完整观察见 [GUI 记录](evidence/network-qualification/gui-observations.json)。

最终包的 GUI 网络准入行为已验证。接收同意至声音播放和最终包人工听音未完成，当前实际网络质量不满足后续启动条件；不再归因于尚未处理的钥匙串授权。先前诊断短测、静音版成功均不替代最终 GUI 音频验收。用户可在网络改善、所选路线重新通过时继续声音短测。原基线集成失败以及每方向 8 小时、声学延迟、其他操作系统／架构的未测边界，继续见 [历史验收记录](ACCEPTANCE-2026-11-06.md)。

后续验收已继续：用户实际同步音乐，活动连接误断开已修复并通过超过 30 秒的正式 GUI 连接保持；随后音乐调度修复版同样经用户允许后接回同一音乐。当前听感反馈为“好转一点，仍偶发短卡顿”，并未完全通过流畅度验收。最新候选 ZIP 已更新；详细边界及证据分别见 [活动连接修复](FIX-2026-11-06-ROUTE-STABILITY.md) 与 [音乐调度修复](FIX-2026-11-06-MUSIC-SCHEDULING.md)。
