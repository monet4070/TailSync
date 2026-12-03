# 音频 MVP 候选交付记录（2026-11-06）

此页保留原 LAN-only 阶段证据。用户随后批准增加 Tailscale／Iroh 网络评估，当前支持边界、候选包与实测结果见 [网络评估记录](NETWORK-QUALIFICATION-2026-11-06.md)。本页旧包信息不作为新网络版本的交付入口。

后续正式 GUI 测试发现并修复 Mac 静音断开，最终候选更新说明见 [静音修复记录](FIX-2026-11-06-SILENCE.md)。

基线 `04f156c9`，实现分支 `codex/audio-mvp`。交付状态：双端功能及候选包已实现，双向真实短测通过；不等同于原方案全部发布门槛通过。用户明确决定“先完成短测和交付，长稳另安排”。

## 真实环境及方法

- Mac：Apple Silicon / macOS 27.0.1；Windows：Windows 11 Home 22631 / x64。
- 校园 Wi-Fi，同一 IPv4 /16、两台物理网卡直接互通；媒体绑定物理 LAN，未经代理、Tailscale 或公网 relay。
- 使用独立诊断 app、临时内存身份及 29894 控制端口，调用与产品相同的共享 host、原生 worker、Opus 和 QUIC 媒体路径。显式授权接收后才启动声音。测试使用低音量双声道信号，证据仅保存样本／峰值／计数，不保存采集 PCM。
- 最终产品 `.app` 的签名验证、原生 dylib 加载自检及原生播放通过；最终产品正常 GUI 配对→请求→授权的完整双机操作尚未验收。诊断 App 的隐私许可不代替正式 App 的许可。

## 双机短测结果

下列数字来自 [evidence](evidence/) 中最终 JSON；30 秒是协调器从双端 active 起计的窗口，统计采样存在约 1 秒刷新间隔，不是声学延迟测量。

| 场景 | 结果 | 关键证据 |
|---|---|---|
| Windows → Mac，30 秒 | 通过 | 收到 3001 包，丢失 6；解码错误／溢出／播放欠载均 0；有效信号解码并提交原生输出；双端停止 |
| Mac → Windows，30 秒 | 通过 | 收到 2872 包，丢失 10；解码错误／溢出／播放欠载均 0；有效信号解码并提交原生输出；双端停止 |
| 接收端拒绝 | 通过 | 未进入 active、未启动测试信号，双端回到 idle |
| 强杀接收 worker | 通过 | 播放后注入强杀，双端回到 idle；独立 worker 生命周期检查通过 |
| 专用 UDP 被阻断 | 通过终止检查 | 注入前有有效音频，约 2 秒内双端结束；故障场景统计含 1 次溢出／重定位、8 次播放欠载，不作为健康网络质量成绩 |

两方向均验证非零采集、非零解码及原生渲染样本；这不能证明用户耳朵听到的声道方向、声学延迟或本机声音混合效果。日常 TailSync 进程一直保留，未覆盖日常安装；只检查了进程存活，没有宣称生产剪贴板／大文件并发全链路验收通过。

## 构建与自动检查

- 音频核心 14 项、worker 1 项通过：编解码、立体声／重采样、时间线、非法包、IPC 取消安全、错误 TLS 身份、重排／丢包、跳变恢复，以及模拟 8 小时 ±500 ppm、模拟 20 分钟 1%／3% 丢包。模拟时间不替代实机长稳。
- Core 单元 1031 通过、3 忽略；Protocol 76 通过；Runtime 已记录套件通过。
- Mac backend 181 通过、7 忽略；Swift 436 执行、2 跳过、0 失败。
- Core／Runtime／音频／worker 严格 Clippy，Mac backend Clippy，格式、生成契约和跨平台 canonical include 检查通过。生产 feature guard 与其 10 项测试通过；诊断 probe 改为显式 Cargo example，仅由 dev-dependencies 启用测试身份。
- Windows 实机 MSVC release worker／backend 编译通过；WPF Release 与 self-contained publish 零警告／错误，Windows 实机 WPF 12 项 smoke 通过。smoke 覆盖原生界面构建，不代替音频交互全流程。
- Mac 候选 `codesign --verify --deep --strict` 通过；最终嵌套 worker `--self-check` 成功加载 Swift dylib；最终候选 `--probe-playback` 249 次回调。
- Windows 候选 worker `--self-check` 通过；backend 的 clipboard helper protocol 3 与 composite health 自检通过。

### 已知原基线失败

扩大的 Rust 集成套件不是全绿：`reliable_event_process::two_process_text_image_reconnect_and_receiver_sender_restart` 的子进程在第 178 行读取测试 clipboard 文件时报不存在，父进程第 271 行失败。本分支复跑同样失败。

从 `04f156c9` 独立归档源码、使用全新 `/tmp/tailsync-audio-baseline-target` 编译，日志明确显示编译基线 Core 后，仍在同位置失败，见 `evidence/baseline-clean-reliable-event.txt`。因此这是可复现的基线问题，本次没有修改相关集成用例或掩盖失败。交付不宣称全部仓库测试通过。

## 候选包与使用

- Mac：`artifacts/audio-mvp/TailSync-Audio-MVP-macOS-arm64.zip`。
- Windows：`artifacts/audio-mvp/TailSync-Audio-MVP-Windows-x64.zip`，自带 .NET 运行时，需保留完整解压目录。
- Windows 已放到 `C:\Users\local-user\TailSync-Audio-MVP-20261106\candidate`。
- Mac 为本机 ad-hoc 社区签名，Windows 未做发行者签名；均为内部候选，未完成公证／正式发布／更新通道验收。
- 候选包不包含诊断 probe、SSH 密钥或测试身份；随包带音频第三方许可证。源文件校验清单见 `evidence/source-sha256.json`，包校验见交付目录 `SHA256SUMS.txt`。
- 先退出两端旧 TailSync，再启动候选。进入连接页完成配对，使用“系统声音接力”，发送端发起，接收端允许；接收端调音量，两端可停止。Mac 正式 app 首次发送时需授予其系统音频录制权限，网络提示需允许本地网络。
- Windows 已清理诊断与故障注入防火墙规则，仅保留候选 backend TCP 19890 和 worker UDP 的入站规则，限制对端为当前 Mac 地址 `192.0.2.10`。换网或 Mac 地址变更后需更新规则。
- 通常无需开启代理；校园网若启用客户端隔离，须改用可互访热点／路由器。

## 待后续验收

1. 每方向连续 8 小时的实机内存、队列及延迟趋势。
2. 同一时钟参考的端到端 p95 ≤150 ms 测量、左右声道听音、本机音频混合。
3. 实际文件同步并发与校验和、真实重排和 1%–3% 丢包注入。
4. 物理拔耳机、睡眠／唤醒、默认设备切换、正式 App 权限拒绝／撤销、正常 GUI 完整授权流程。
5. macOS 13 接收／启动、14.2 发送、其他架构、Windows 10；正式签名、公证和更新。

以上未测项不能记为通过，当前仅声明已测环境上的候选短测结果。
