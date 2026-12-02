# Iroh 双端离线排查（2026-11-07）

## 结论与当前状态

当前连接已恢复。此次故障集中在 Mac 长期运行的 Iroh endpoint 中继接收路径；ID 公布、LAN/Tailscale 交换和配对身份均正常。重启同一个 Mac 后台、保留原包和原身份后，Windows 只用原 Iroh ID 即可连接，并升级到约 10 ms 的直连。

这确认了需要恢复的是 Mac endpoint 的运行状态。未能从故障发生前的日志进一步确定 Iroh 内部何时、为何出现该中继状态，因此没有将原因归结为特定代理软件或校园网策略。

## 证据

- 通过两端 Tailscale IP 对 UDP 19889 的现有发现服务查询：Mac ID 为 `f33a6650…`，Windows ID 为 `f715a2bd…`，与两端日志及对方连接目标一致。
- 两个 ID 对应的公开签名地址记录均可获取，时间戳持续更新。Mac 公布 US West 中继，Windows 公布 Asia Pacific 中继。通过代理和直接 HTTP 读取记录得到相同结果。
- 故障时，Windows → Mac 的 ID-only 和显式中继寻址均在 15 秒超时；同一 Mac 上的独立临时 endpoint → Mac 正式 endpoint 的 ID-only 探针也超时。
- 增加现有 Tailscale IP 和 Iroh UDP 端口作为直接路径提示时，两方向 RTT ALPN 握手均成功，约 10–19 ms。这走的是 Iroh QUIC，不是把 TCP 传输误当成 Iroh。
- 同期 Mac → Windows 的临时 endpoint ID-only 探针成功；实际应用此前的失败说明持续运行 endpoint 的状态与新建 endpoint 有差异。
- 仅重启 Mac daemon 后，Windows → Mac ID-only 探针在约 1.9 秒成功，并从中继升级为约 10 ms 直连。
- 在 Mac 正式界面临时选择 Iroh-only，两端日志均出现 `Authenticated peer iroh:…`，完成真实 Noise 身份校验及业务会话。随后恢复 Mac 原来的自动模式；未变更 Windows 连接模式、配对或密钥。

## 地址更新流程

代码仍在下列路径处理地址交换：

- `shared/platform-network-server.rs`：LAN/Tailscale 入站连接认证后，记录对端握手携带的 `iroh_endpoint_id`。
- `shared/platform-network-pool.rs`：出站安全握手成功后同样更新对端 Iroh endpoint ID。
- LAN、mDNS 和 Tailscale 发现会携带 Iroh ID。
- Iroh 专用连接还会校验握手声明的 ID 与实际拨号目标一致。

ID 交换提供稳定的对端标识。实际中继、UDP 路径及公开地址解析仍由 Iroh 运行时维护；知道正确的 ID 不代表这些运行时路径必然可用。

## 排查时的恢复缺口与后续修复

`IrohEndpointRegistry::ensure_endpoint` 在持有已有 endpoint 时直接复用；当前失效处理主要响应监听终止。`reconnect_peers` 清空对端连接池和发现缓存，并恢复剪贴板监视，不会重建已有 Iroh endpoint。Mac 唤醒也调用这条命令，因此可能留下本机 API 健康、但中继接收失效的状态。

上述为最初排查时的状态。随后已完成稳定身份、仅中继自检、连续失败和冷却策略、活动会话保护及自动重新绑定，并在 Mac／Windows 做真实中继故障注入验证和部署。见 [Iroh 自动恢复与 Windows 声音接力对比度](IROH-RECOVERY-AND-WINDOWS-CONTRAST-2026-11-07.md)。不因单个对端离线就无条件重建所有连接；原始 Iroh 内部失效的具体触发原因仍未确定。

## 工具和记录

新增 `shared/rust-core/examples/iroh_path_probe.rs`：临时随机身份、RTT ALPN、可选 relay/IP 提示；不访问应用配置、剪贴板、配对或音频。它的 `connected=true` 只代表 QUIC RTT 协议连通，业务身份认证另外以两端正式日志确认。

证据目录：`artifacts/audio-mvp/iroh-offline-20261107/`。包括发现结果、公开地址读取、双向路径对照、重启时间和正式应用前后日志；没有修改代理配置或系统字体设置。
