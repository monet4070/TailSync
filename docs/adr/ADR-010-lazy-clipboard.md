# ADR-010：按需延迟剪贴板（Lazy Clipboard）

日期：2026-11-27。适用 macOS 与 Windows 的共享协议、Core 及平台剪贴板适配层。

## 背景

在原先的同步模型中，只要本机复制大图、图文复合内容或大文件批次，发送端就会立即向所有已启用的已配对设备推送完整正文。当目标设备并未打算粘贴该内容时，这种急切推送会浪费局域网/Tailscale/Iroh 带宽、在不粘贴的设备上写入历史库并触发额外的图片解码与剪贴板写入。

## 决定

1. **混合延迟策略（Hybrid Delayed Rendering）**
   - 小段纯文本（`<= 64 KiB`，`LAZY_TEXT_EAGER_THRESHOLD`）按便携语义统一保持立即推送（无论来自 `TextPayload` 还是开启复合捕获后的纯文本 `CompositePayload`，均按原始 UTF-8 字节长度判定，不计容器封装开销，且不误降级含 HTML/RTF/PNG 或不完整投影的富内容），确保零粘贴延迟且源设备休眠后仍可粘贴。
   - 超过 64 KiB 的纯文本、图片（`ImagePayload`）与不依赖后续网络图片归档补更的图文复合内容（`CompositePayload`），在双端协商 `lazy_clipboard` 能力且设置 `lazy_clipboard_enabled = true` 时，默认先广播轻量元数据 `ClipboardOffer`；生成 Offer 仅按 PNG 头信息判定 `IMAGE_BITMAP`（零像素预解码/DIB 预分配），若生成异常或供货池饱和则自动退回急切直推，绝不吞掉本机复制。
   - **含外部图片引用、已绑定归档补更（`ArchiveUpdate`）、同时提供 HTML 和 RTF，或需要生成 RTFD 的复合内容留在急切复合路径**。这样接收端可立即建立 base history row，再应用归档补更，并保留急切恢复的富格式兼容性。接收端也拒绝旧端发来的 HTML + RTF Offer，不登记无法兑现的格式。
   - **文件批次（`FileBatch`）明确留在原有 24 小时断点续传链路**（见 `docs/features/resumable-file-transfer.md`），且接收端生产入口对合法 `FileBatch` Offer 明确回复 `Rejected`（不修改剪贴板），让混合构建发送端安全回退至可靠续传；协议编解码仅作前向保留。
2. **协议与能力协商（v5 专属，向后兼容）**
   - `shared/tailsync-protocol/src/lazy.rs` 新增六个 v5 专属命令：`ClipboardOffer (0x0114)`、`ClipboardOfferAck (0x0115)`、`ClipboardFetchReq (0x0116)`、`ClipboardFetchChunk (0x0117)`、`ClipboardFetchComplete (0x0118)`、`ClipboardFetchReject (0x0119)`。
   - 全部命令在 `LEGACY_VERSION (0x04)` 及未协商 `CapabilitySet::lazy_clipboard` 的会话中从帧头即拒绝，并提供环境变量熔断开关 `TAILSYNC_DISABLE_LAZY_CLIPBOARD`。
   - `ClipboardOffer` 仅包含 `offer_id`、时间戳、剩余 TTL（上限 5 分钟）、类型、规范格式掩码、字节长度、BLAKE3 内容摘要及图片尺寸，不携带原始剪贴板正文或本机路径。
   - 若对端未协商 `lazy_clipboard`，或对端在设置中关闭 `lazy_clipboard_enabled` 而返回 `LazyOfferAckStatus::Rejected`，发送端自动回退到原有的急切推送链路，不丢事件、不误报警告。若对端暂停整个同步，则返回可重试错误而不是要求降级直推。
   - 同一待投递复合事件发出过结果不明的 Offer 后，即使重连失去复合能力，也不再生成另一个旧版事件 ID 兜底；只能按原身份继续，或按不支持的复合投递结束。首次收到明确 `Rejected` 且无更早未决尝试时，仍可选择原有兼容表示。
   - 新版节点在握手中单独声明其是否禁收 Lazy Offer；设置关闭或启动时 helper 自检不可用只关闭接收，不关闭既存承诺的拉取协议。对方读取到禁收标志时直接直推，旧版仍可走原有拒绝后回退。设置切换后，旧接收声明在下一次心跳触发重新协商。
3. **源端供货池复用 ADR-009 加密发送缓存并与投递绑定**
   - 文本/图片/复合内容通过 `SharedEvent::encode_shared_with_lazy_async` 仅在存在 `LazyOfferStore` 时绑定供货句柄，共享同一份 ADR-009 加密磁盘句柄（`DiskPayload`），零额外磁盘拷贝、零常驻明文内存占用，上限 64 条活跃 offer 并按 TTL/LRU 回收。
   - 实际投递前 `deliver_pending_frame` 经 `LazyOfferStore::prepare_wire_offer` 在短锁内实时核验供货记录仍在池内、剩余 TTL `>= 15s`（把线协议 `ttl_ms` 收窄为实际剩余源端 TTL），并**将该条供货标记为到期前不可驱逐租约（`pinned_until_expiry`）**，确保已发出/已 `Accepted` 的承诺在已公布有效期内不被后续 64+ 次复制驱逐；若 64 槽全部被未到期租约占满，新未发事件自动走急切直推，租约到期后正常回收；若已被驱逐、无 store 或临近过期，同样安全回退急切直推。接收端同时按 `min(offer.ttl_ms, max_ttl_ms - elapsed)` 计算有效剩余 TTL，绝不重置已消耗的源端时长。
4. **接收端 OS 原生延迟渲染、实例隔离、到达时序与防回声**
   - `ClipboardOffer` 到达后、等待同事件锁和收件记录之前单独采样 revision。无法读取 revision 时不注册。Windows 在持有 `OpenClipboard` 时核对 revision，保证 Offer 到达后、本次发布前完成的本机复制优先。**macOS 禁用系统剪贴板的延迟接收（TS-LAZY-02）**：AppKit 的 `changeCount` 与 `clearContents()` 不是原子操作，事后检查不能恢复已清空的本机复制。macOS 在握手中声明禁收，仍可发送 Offer、响应拉取并接收传统直推。Swift helper 的延迟注册仅供私有命名板测试；普通直推沿用原有剪贴板写入语义，不声明原子 CAS。
   - 注册超时时，`CancelRegister` 的加锁、发送及等待回执共用取消宽限。先检查 helper 会话并编码 `Register`，再按认证设备与事件 ID 持久化登记意图。确认未发送任何字节时自动移除意图；即使等待落盘的调用超时或取消，清理也持有同事件锁，直到撤销登记，避免重试撞上晚提交（TS-LAZY-12）。helper 明确确认未触板时同样撤销登记，允许急切回退。若已发送字节但无法确认结果，则保留意图、终止会话并返回临时错误；同事件重试无法验证活跃注册时结算为 `Superseded`，不重写剪贴板。若进程在落盘与发送之间突然退出，重启仍按不确定处理（TS-LAZY-05）。新守护进程只用自检声明 `lazy-register=1` 的 helper；更新守护进程时应配套更新 helper。
   - 复合内容 Offer 仍要求双方协商 `composite_clipboard`，接收端复合功能可用且数据库已具备复合表。延迟渲染不声明 RTFD；需要 RTFD 的 HTML 留在急切路径。自动直推与历史恢复都经过平台预处理；macOS 在动剪贴板前生成并验证 RTFD 附件，转换失败则保留历史而不发布不完整的剪贴板内容（TS-LAZY-08）。
   - 接收端在原生注册前对源端做 1.5 秒有界的认证回程验证（同一设备公钥、Lazy 能力、`HeartbeatAck`）。回程不可用时直接拒绝 Offer，由同一入站连接上的直推兜底，不先覆盖当前剪贴板；粘贴时重新连接最多等待 3 秒。探测和拉取专用连接不推进文件接收代次。
   - 暂停同步拒绝接收新的 Offer，不撤销已注册的承诺。源端只向该 Offer 已发给的、仍获授权的认证公钥兑现，且整次响应写入有截止时间；过期和撤销授权仍会拒绝。
   - 共享宿主 `shared/platform-lazy-clipboard.rs` 管理常驻子进程 `--lazy-serve`（macOS `clipboard-helper.swift` 基于 `NSPasteboardItemDataProvider`，Windows `tools/clipboard-helper` 基于 `HWND_MESSAGE` + `SetClipboardData(fmt, NULL)` + `WM_RENDERFORMAT` / `WM_DESTROYCLIPBOARD`），全部本地 IPC 命令与事件（`Register`/`Registered`/`Provide`/`Provided`/`Finished`/`Clear`）均绑定单调本地 `registration_id`，以 `pending → active` 实例提交和 FIFO 命令队列隔离同 `offer_id` 重试、超时/迟到回包与定向 `Clear`；同时按 `(source_device_id, offer_id)` 跨 lazy 与 eager（`TextPayload` / `ImagePayload` / `CompositePayload`）双向维护统一终态结算与持久 `EffectJournal` 去重：
     - **Lazy → Eager**：仅当原已确认注册实例仍未粘贴、未过期且当前系统剪贴板 revision 与 `registered_revision` 一致时，才允许就地升级，并将该 revision 传到原生写入；未知 revision 按 superseded 处理。
     - **Eager → Lazy**：`ClipboardOffer` 入口结合内存终态表与持久 `effect-journal-v1.db`（跨重启有效）执行双向去重；直推已结算的事件在开启 lazy 后重送 Offer 直接幂等回复终态且不触发 OS 注册；未决/进行中的持久直推 claim 不允许被 Offer 覆盖。
     - **进行中并发语义**：首次 Offer 注册与直推接收共用同一个按认证设备与事件 ID 索引的锁；等待超时返回可重试临时压力错误，不触发直推降级。加密待落库记录在原生确认和历史提交期间阻止同事件的急切路径结算；如果旧版本已提前以非 `Applied` 结果结算，补写仍保留已确认的正文且不重新触碰剪贴板（TS-LAZY-07）。
   - 只有通过原生发布预检的完整复合内容才生成 Offer；缺格式、存在未绑定外部图片、PNG 解码失败或 HTML 内联超限的内容继续走急切路径，保留其历史处理逻辑。接收端首次渲染时缓存平台快照，后续格式共享该快照；Windows `CF_DIBV5` 仍按需通过 `png_to_packed` 和 `encode_dib_v5` 转换。拉取及渲染使用独立于采集和发送的 256 MiB 工作预算，已生成的快照也计入该预算，直到活动注册释放快照。
   - 注册延迟格式时同时写入急切控制标记 `org.tailsync.clipboard-source` 与 `org.tailsync.lazy-offer`（已纳入 `native-capture-policy.json`）。监听循环与两端 helper 在读取任何格式正文前先识别 `is_own_lazy_revision` 或 `org.tailsync.lazy-offer`，彻底避免本机监听触发自身延迟渲染导致回声死循环。
   - Windows 延迟注册还写入 `ExcludeClipboardContentFromMonitorProcessing`，让尚未拉取的承诺不进入系统 `Win+V` 历史或云剪贴板；普通粘贴及 TailSync 自己的历史不受此标记限制。
   - 同一粘贴动作下应用并发请求多个已声明的格式（例如 HTML 与纯文本）时，`LazyClipboardManager` 通过单飞（single-flight）`watch` 通道保证仅发起一次认证网络拉取。
   - 源端 Offer 到期后不能开始新的网络拉取；已经验证并缓存的正文仍可为同一活动剪贴板注册渲染后续格式，直到该注册被取代，不再依赖源端在线。
   - 单图拉取后仅保留接收端的加密临时文件引用，解密和渲染占用按需归还，不长期持有 RGBA。临时图像缓存单独限额 128 MiB，不挤占发送 Outbox；最后一个活动引用释放即删除。macOS helper 在收到 PNG 承诺时也提供按需 TIFF，将其从同一份 PNG 数据转换后再确认粘贴成功。
   - 拉取与格式渲染共用端到端统一总截止时间（守护进程 `LAZY_PASTE_FETCH_DEADLINE = 15s`，两端 helper 等待上限 `18s` 且仅接收在途 `req_id`，丢弃逾期结果），核验分块及整包 BLAKE3 摘要与原 `ClipboardOffer` 一致。
5. **历史记录语义**
   - 接收端仅收到 `ClipboardOffer` 时不写入本地 `HistoryDB`，不污染未粘贴设备的历史列表。
   - 首次成功接受 Offer 时发送轻量到达提示，无历史条目 ID。粘贴拉取、渲染或原生写入失败时，以限频本地提醒和历史警告告知用户在源设备重新复制；通知不包含剪贴板正文和底层错误细节。
   - 向 helper 发出 `ProvideResult { ok: true }` 前，在同事件锁内持久化未结算认领和加密暂存正文；`EffectJournal` 不存正文。`lazy-history-v1.db` 使用 SQLite `synchronous = FULL`，限额 64 条、128 MiB，满时不驱逐已确认项，而是拒绝本次提供；未确认项满 24 小时后可在后续暂存时清理。
   - 只在收到身份、请求和时限均匹配的 `Provided { ok: true }` 并持久化确认后，才在启动或存储恢复时把暂存项幂等补写到可用的磁盘 `HistoryDB`。向 RAM 降级不算落盘；补写不依赖再次粘贴。同一事件仍有待处理的历史时，急切重试返回临时压力而非提前 ACK。原生写入成功到确认落盘之间仍有崩溃窗口，未确认的正文不自动生成历史。

## 设置与控制

- `Settings` 与 `SettingsPatch` 新增 `lazy_clipboard_enabled: bool`（默认 `true`），两端通用设置页同步提供开关。
- 运维/排障可通过 `TAILSYNC_DISABLE_LAZY_CLIPBOARD=1` 立即在会话握手层关闭协商并回退至原有急切同步。

## 双设备验收

| 场景 | 预期 |
| --- | --- |
| 两台已配对设备仅允许 A 主动连接 B，且无其他可用回程；A 复制大图 | B 在发现回程不可用后走同连接直推，不注册无法兑现的延迟格式；普通粘贴和历史记录都可用。 |
| Windows 接收端开启系统剪贴板历史和云剪贴板；源端向它同步大图 | 粘贴前无拉取，`Win+V` 不出现该 Lazy 项；普通粘贴拉取成功后，TailSync 历史新增一项。Windows 的标记只约束系统监控，不保证阻止第三方剪贴板管理器主动读取。 |
| 收到 Offer 后任一端暂停同步，再粘贴；随后源端再次复制 | 已接受的活跃 Offer 可兑现；暂停期间不会接收新 Offer。撤销设备授权后不能再拉取。 |
| 成功粘贴后重启接收端，在有效期内以相同认证设备及事件 ID 重发同一正文 | 不恢复原剪贴板、不覆盖重启后的新本机复制、不新增历史条目。 |

**可重复验收：**使用隔离测试数据与测试设备，不必修改防火墙、生产配置或系统同步账号。

- Windows 本地剪贴板历史：在剪贴板为空、已关闭跨虚拟机剪贴板共享和账号漫游的交互式桌面运行 `windows/scripts/test-lazy-clipboard-history.ps1 -HelperPath <本次构建的 helper.exe>`。脚本先确认系统历史会收录普通测试项，再检查同一历史服务没有提前读取或收录 Lazy 条目、显式粘贴可用，最后清理测试项并还原本地历史开关。此测试不启用云账号漫游。
- Windows 原生离线恢复：在 Windows SSH 的会话 0 中，用独立 `TAILSYNC_DATA_DIR` 和 `TAILSYNC_WINDOWS_ISOLATED_HELPER`（本次构建的 helper 绝对路径）运行 `cargo test --locked --manifest-path windows/src-tauri/Cargo.toml --lib windows_isolated_native_paste_recovers_history_after_storage_outage -- --ignored --nocapture`。仅允许初始为空的 `Service-*` 窗口站剪贴板。注入历史库存储不可用，使用实际 Win32 延迟渲染和生产持久化链路；验收首次读取成功、恢复只补写一条、复读没有触发第二次取数。此测试不操作登录桌面剪贴板，也不能替代桌面监听器或云同步验收。
- 单向 TCP：在源设备上用独立 `TAILSYNC_DATA_DIR` 构建并运行 `cargo run -p tailsync-core --example lazy_one_way_sender -- key`，源设备不要监听 `19890`。在接收设备上用独立 `TAILSYNC_DATA_DIR`、源公钥 `TAILSYNC_ONE_WAY_SOURCE_KEY`、源地址 `TAILSYNC_ONE_WAY_SOURCE_IP` 和私有监听地址 `TAILSYNC_ONE_WAY_BIND`（可用 `IP:0` 或现有入站规则允许的空闲端口），按接收端平台选择 `macos/src-tauri/Cargo.toml` 或 `windows/src-tauri/Cargo.toml`，运行 `cargo test --manifest-path <接收端清单> --lib lazy_one_way_receiver_saves_eager_fallback_without_registering -- --ignored --nocapture`。把 `READY` 行里的地址和公钥交给源设备的同一探针执行 `send <接收地址> <接收公钥>`；应看到文本和图片分别获 ACK，接收端各写一次历史、没有进入原生延迟注册。夹具支持 LAN 和 Tailscale，并使用记录型剪贴板，不覆盖登录桌面的剪贴板。
- macOS 握手禁收：在同一接收夹具设置 `TAILSYNC_TEST_MACOS_LAZY_OPT_OUT=1`，让其使用 macOS 正式能力声明；源端改用 `send-eager`。该模式不接触源端的生产 `19890` 监听，只在两台设备之间的临时连接验证：大文本和图像各直推、落库一次，从未发送 Offer。

**历史验收记录（2026-11-30，不代表后续修订）：**Windows 11 虚拟机的本地系统历史通过正、负对照；保持云漫游关闭，只验证原生写入了系统文档规定的排除标记。虚拟机到 macOS 宿主的私有网络上，源端未监听回程端口，大文本和 1536×1024 RGBA 图片均先发 Offer、再沿原连接直推；接收端未进入延迟注册，每种内容只写入一次历史。
