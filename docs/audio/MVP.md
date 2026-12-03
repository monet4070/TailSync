# 系统声音接力 MVP

实施基线：`04f156c9`；独立分支：`codex/audio-mvp`。此文档描述当前候选实现，不把编译或模拟测试算作双设备验收。

## 用户流程

1. 两台设备完成配对，选择当前连接模式允许的 LAN、Tailscale 或 Iroh 路线。用户于 2026-11-06 明确批准将原 LAN-only MVP 扩展到三种现有连接方式。
2. 在声音窗口选择播放模式并点击“发送声音”；“检测网络”为可选的预检，不是发送前的手动步骤。检测只交换数据报，不打开音频设备。
3. 接收端在 30 秒内选择输出和初始音量，再“允许接收”或“拒绝”。等待确认期间仅准备网络端点；允许后在专用媒体连接上自动检测，双方报告、模式和准入批准均通过才开启原生音频。双方支持快速启动时采用约 1 秒／100 包短测，旧对端及手动检测保留完整 500 包窗口，详见[快速启动与显示切换](FAST-START-SMOOTH-DISPLAY-2026-11-08.md)。
4. 接收端可调节远端音量；两端均可停止。远端声音通过共享输出与本机声音混合。活动会话显示已生效模式，更改模式须停止后重建。
5. Mac 对保持唤醒的开合盖／显示配置切换先静音，配置结束且稳定 500 ms 后自动恢复；默认输出改变时在原会话内尝试有界重建。显式输出设备不可用、实际休眠、持续断网、授权撤销或不可恢复的 worker 故障仍会结束会话，重新开启须由用户主动操作。

默认不修改发送端的系统音量。不能承诺发送端扬声器静音、受保护内容采集、蓝牙延迟、多声道采集或任意公网线路可用性。Windows 采集支持默认端点的单声道／双声道 Float32、PCM16/24/32；不支持的格式明确报错。

校园网可能隔离同一 Wi-Fi 的客户端。代理不能取消这种隔离；可分别检测 Tailscale 或 Iroh。Iroh 显示实际使用直连还是中继。只有显式选择且检测达标的路线开放音频，不暗中回退到未检测路线。短时检测不能保证后续网络持续稳定。

## 实现边界

- `shared/tailsync-audio`：48 kHz 双声道、480 样本／10 ms、Opus Audio 192 kbit/s；PCM 格式归一、Sinc 异步重采样、漂移控制、报文、统计和有界抖动缓冲。
- `tools/audio-worker`：按会话启动；所有原生 I/O、编解码和媒体网络在此进程。Mac 从同目录加载 Swift dylib；Windows 使用 WASAPI 共享 Loopback／普通共享输出。
- `macos/audio-native/AudioNative.swift`：14.2+ Process Tap、private aggregate device、AVAudioEngine/AVAudioSourceNode。C ABI 回调只搬运预分配的 Float32 PCM，不编码、不联网、不记录日志。
- `shared/platform-audio.rs`：两端共用的控制编排。现有 Noise 控制连接负责已配对设备身份、用户确认和临时证书交换；专用控制连接在进入剪贴板／文件接收 epoch 之前分流。
- LAN/Tailscale 使用 Quinn TLS 1.3、固定 ALPN 和双向临时证书认证，证书由 Noise 授权交换，绑定固定地址／端口。LAN 保留物理网卡、同网段私有 IPv4、TTL=1 及禁止 migration；Tailscale 独立选择真实的 100.64/10 本机接口，TTL=64。
- Iroh 媒体使用独立临时 endpoint/key、固定 ALPN、Noise 授权的 endpoint 身份，不读取应用持久密钥或数据库。允许 N0 官方 HTTPS relay，不做新增端口映射。已检测的直连只刷新 UDP 端口时不断流；IP 变更、直连与中继互切或路径不明时暂停收发新音频，每 100 ms 复查。一秒内恢复到已检测的路径才继续，否则停止并要求重新检测。
- 三种媒体都只使用 DATAGRAM；唯一最多 64 字节的可靠单向流确认 session，不做可靠媒体重传。
- `audio_profiles_v1` 须与 `audio_quality_v1` 双方协商；`audio_fast_start_v1` 独立协商快速启动。当前完整组件为 worker IPC 4、profile 1、Mac dylib ABI 2。旧质量协议对端仅在显式兼容基线下省略 profile 字段；新模式不静默回退。不改变 identity/base 4、data frame 5 或数据库 schema。
- UI：SwiftUI／WPF 独立声音窗口，连接页保留入口；请求到达时打开声音窗口，确认前不播放、不采集。不改动 WinUI 演示工程。

固定实验模式见 [C 批记录](BATCH-C-2026-11-07.md)：兼容基线为网络等待 30 ms／PCM 目标 20 ms；延迟优先为 20／20 ms；连续性优先为 80／40 ms。两个新模式尚未通过共同采样声学／听感验收，不能将缓冲参数之和作为整机延迟。默认保持兼容基线。

## 网络准入

每方向在实际媒体连接上以 10 ms 间隔发送 500 个 300 字节探测包，另有回显；预热与 drain 不计入测量。要求双方丢包 ≤1%、连续缺包 ≤20 ms、p95 相对传输抖动 ≤15 ms、p95 数据报 RTT ≤80 ms，且测量期间路线稳定。迟到预算按已确认模式的 30／20／80 ms 重算，超过预算的包 ≤1%；旧 `late_percent` 继续表示 30 ms，新模式缺少精确分布时拒绝准入。应用载荷总量约 0.33 MB，含 QUIC／底层隧道头部更多。这不是通用带宽测速，也不以 RTT 代替声学端到端延迟。

检测结果绑定配对 key、路线、profile 和本机接口环境，最多缓存 64 项、30 秒有效。后端强制检查，不能绕过灰色按钮启动。详见 [网络准入记录](NETWORK-QUALIFICATION-2026-11-06.md)及 [C 批准入版本](evidence/batch-c/profiles.json)。

30 秒仅限制发起新会话，不会停止已在传输的声音。全机接口快照变化只使缓存失效；活动 LAN/Tailscale 会话检查绑定路径，Iroh 检查实际选中的媒体路径，不因未使用接口或地址更新而终止。修复依据见 [活动连接误断开](FIX-2026-11-06-ROUTE-STABILITY.md) 和 [播放中断连复盘](ACTIVE-DISCONNECTS-2026-11-21.md)。

## 资源与终止策略

| 边界 | 限制／行为 |
|---|---|
| 原生 PCM 环 | 7,680 个交错 Float32 样本；48 kHz 时最多 80 ms；SPSC、预分配；溢出保留声道配对并计数 |
| 编码帧 | 480 样本／声道；序号和采样时间戳连续，不使用 RTT 充当延迟 |
| UDP 包 | 最大 1,100 字节；含 session 代次、u64 序号、u64 采样时间戳、样本数和长度 |
| QUIC DATAGRAM | 发送缓冲 2,400 字节、接收缓冲 9,600 字节；相当于约 2／8 个最大包，较小音频包可容纳更多；不使用可靠媒体流 |
| 抖动缓冲 | 默认最多 8 帧，初始 30 ms；首次播放前只留近期 4 帧并单独记录启动丢弃；播放期时间线跳变保留原重置策略；缺包调用 Opus PLC |
| 时钟 | 按序号与到达时间估计发送时钟，调整包播放间隔；按输出占用反馈执行 Sinc 重采样，修正独立声卡时钟 |
| 调度中断 | 活动 worker 的调度间隔达到 2 秒即结束；采集 tick 间隔达到 100 ms 时丢弃积压，不补播旧声音 |
| 短调度恢复 | 媒体处理与后台 executor 隔离；原生 PCM 未空且余量不超过 40 ms、下一帧可用时，最多为 30 ms 迟到提供有限补齐；每 tick 最多三帧 |
| 媒体断流 | 接收端首包前最多等待 30 秒，之后连续 3 秒没有可接纳的音频帧即停止；队列耗尽后重新到达的连续新帧可重建播放时钟，重复包不能保活 |
| 连接无响应 | 专用直连 QUIC 的 idle 配置为 2 秒、Iroh 为 12 秒；活动控制心跳默认 3 秒，仍有近期媒体收发时最多 6 秒；worker 的父进程心跳仍为 3 秒 |
| worker IPC | 单条 JSON 行最多 8 KiB；部分读在 select 取消后保留；EOF 结束进程；8 条本地控制队列 |
| 控制写入 | 500 ms 超时；停止／撤销后退出 worker，不能重用旧 session 控制新会话 |
| 默认关闭 | 会话只在内存中；升级、重启不恢复采集；`TAILSYNC_DISABLE_AUDIO=1` 禁用能力与入口 |

Mac 发送期间额外在会话开始时的输出设备上运行全零的 AVAudioSourceNode，维持输出时钟，使 tap-only aggregate 在没有应用播放时仍产生静音 PCM；不开启麦克风，不改变默认输出和系统音量。Hardened Runtime 的主 App 与 worker 均带 audio-input entitlement，构建脚本显式校验，避免系统拒绝音频输入管线。

Windows 在会话期间申请 1 ms 调度粒度并使用 MMCSS Audio，退出时释放；Loopback 设备位置与已补静音对齐，避免重复推进采样时间线。播放回调在启动时预缓冲 3 帧，随后只搬运 PCM。Mac 原生对象的创建、检查和销毁在同一专用线程，权限等待不阻塞 Quinn。

Windows 已产生 PCM 后，若原生采集停顿达 250 ms，媒体线程按 10 ms 的时间线发送静音，不补发积压帧；采集恢复后丢弃旧缓存，沿用原会话。连续 4 秒没有原生采集进度则停止；从未产生过 PCM 的启动仍限 2 秒。用户选择“系统默认”且端点变化或 WASAPI 返回可恢复的失效错误时，在原会话内最多重开 5 次；连续稳定运行 30 秒才恢复重试额度。显式绑定的输出失效、拒绝访问或不支持的格式均不换设备重试。

进程隔离用于故障隔离；未声称 worker 是 OS 安全沙箱。worker 不继承本地 API capability token，不持有 TailSync 身份私钥或历史数据库。

## 构建

要求 Rust 1.91、CMake 3.x、平台 C/C++ 工具链；复用现有 Iroh 1.1.0，不升级。libopus 静态链接，首次构建需要 CMake。依赖固定在根目录、两平台与诊断工具 lockfile。当前 Rust 1.91 + macOS 27 的 dyld 对被 strip 的 proc-macro dylib 报 LINKEDIT 对齐错误，因此 release build-override 保留构建工具符号；产品二进制仍 strip。

Mac 原生候选（不覆盖日常安装）：

```sh
TAILSYNC_COMPOSITE_CLIPBOARD=1 \
TAILSYNC_APP_BUNDLE=/absolute/new-directory/TailSync.app \
/bin/bash macos/build-mac.sh
```

社区 ad-hoc 包仅为音频 worker 设置 `disable-library-validation`，以加载同目录、已签名的 Swift dylib（两者没有 Team ID）；其他 Hardened Runtime 项不放开。Developer ID 签名路径保留默认 library validation。打包后运行真实原生库加载自检。

脚本构建并签名音频 worker 和 Swift dylib，加入 `NSAudioCaptureUsageDescription` 及第三方许可证，验证所有 Mach-O slice 的最低部署版本为 13.0。发送的 API 可用性门槛为 14.2；目前真实采集证据仅对应 macOS 27.0.1 / arm64，不能据此宣称其他系统和架构均已验收。

Windows WPF（从源码构建需安装 .NET 10、Node.js 24（附 npm）、Rust MSVC、CMake 和 Visual C++ 构建工具）：

```powershell
cd windows/native-ui
.\build-wpf.ps1 -Publish
# 使用已有后台时必须同时提供对应架构的 worker：
.\build-wpf.ps1 -Publish -BackendExecutable C:\candidate\TailSync.Backend.exe `
  -ClipboardHelperExecutable C:\candidate\tailsync-clipboard-helper.exe `
  -AudioWorkerExecutable C:\candidate\tailsync-audio-worker.exe
```

应使用完整目录，包含 WPF、Backend、clipboard helper、audio worker 及许可证；构建脚本核对 PE 架构及 worker 自检。Windows 防火墙须允许本程序与音频 worker 的局域网通信；校园网的客户端隔离不能通过应用设置绕开。

## 自动检查与本机证据

2026-11-06 的状态见 `docs/audio/ACCEPTANCE-2026-11-06.md`。以下命令只证明其覆盖的边界：

```sh
cargo test --locked -p tailsync-audio -p tailsync-audio-worker
cargo clippy --locked -p tailsync-audio -p tailsync-audio-worker --all-targets -- -D warnings
cargo test --locked -p tailsync-core -p tailsync-protocol -p tailsync-runtime
TAILSYNC_WEB_SVG_RENDER_TESTS=1 swift test --package-path macos/swift-ui
node shared/schema/generate-local-commands.mjs --check
node macos/scripts/check_cross_platform_sync.mjs --win-root windows --mac-root macos
```

`worker --self-check` 校验版本、编解码、临时证书及 Mac 原生库 ABI，不打开声卡或监听网络。`worker --probe-lan <IPv4>` 只报告可用物理 LAN 路径。`python3 scripts/check-audio-worker.py <worker> --peer <on-link-ip>` 只绑定本机 socket、验证 IPC／父进程 EOF／强杀，不授权采集，也不向对端发送数据。`--probe-capture`／`--probe-playback` 是显式原生诊断入口；采集探针只输出样本量和能量，不保存 PCM。`--probe-playback-profile compatibility|latency|continuity` 只向实际输出回调供给有界全零 PCM，检查模式的 callback 边界与消费；不包含网络、编解码或声学测量。正式采集权限应通过最终 `.app` 的正常流程由用户授权。

## 验收范围与后续出口

- 两方向已通过独立临时身份、专用端口的真实双机控制／媒体诊断；具体时长、统计和故障场景见验收记录。正常 GUI 全流程、物理听音和所有设备组合仍应单独验收。
- 两个相反方向同时请求只能保留一条流；拒绝／超时／停止／解绑后不播放，不允许旧代次控制新会话。
- 未配对、错误证书／Iroh 身份、未评估或过期路线、质量不达标、旧客户端及异常包被拒绝。
- 显式绑定的接收设备不可用时不自动转扬声器；两端均对默认设备变化尝试有界恢复，Mac 显示切换采用主动静音；实际休眠、持续断网及强杀 worker 会结束接力；剪贴板与文件同步继续可用。
- 每方向真实连续 8 小时，记录整个进程树内存、各级队列、丢帧和延迟；模拟 8 小时不能代替这项。用户于 2026-11-06 明确选择“先完成短测和交付，长稳另安排”，本次不执行长稳，也不将其标为通过。
- 实际网络注入乱序和 1%–3% 丢包，同时传文件，验证文件校验和不变、无旧音频补播、无秒级排队。
- p95 ≤150 ms 的测量使用同一时钟采集发送端默认输出和接收端有线／USB 输出，利用已知测试信号互相关统计差值，并说明参考点、输出设备和测量误差。不用 RTT 替代。

延迟优先／连续性优先模式的初步探索见 [延迟模式探索](LATENCY-MODES-2026-11-06.md)，闭环模型见 [B 批记录](BATCH-B-2026-11-07.md)，当前双端实验实现见 [C 批记录](BATCH-C-2026-11-07.md)。日常运行包未替换；独立候选保留 30 ms 默认兼容基线，模式收益待 D 批实测。

实机元数据归因、执行线程隔离、启动积压和原生余量补帧的离线优化见 [运行时调度修复记录](FIX-2026-11-06-RUNTIME-SCHEDULING.md)。当前源码的 Windows 原生构建与静音 smoke 已进入后续批次验证；双机听感、共同采样和收益结论仍待现场验收。
- 验证 macOS 权限拒绝／撤销、13 启动／接收、14.2 及目标架构、Windows 实际安装包／签名／更新。完成后再扩大公开支持声明。
