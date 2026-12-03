# Windows 端第三方应用图片分析链路对齐方案

日期：2026-11-04（Asia/Shanghai）。基线：分支 `codex/clipboard-onboarding-fixes-2026-10-31`，提交 `bc5ff769dbf0f969977c50b2d30dbe856909087e`。本文基于源码阅读，未编译、未在 Windows 原生运行、未触碰任何真实剪贴板。

## 1. 结论

**两端在下游是一致的，在上游接入点不一致。**

- 下游（网络图片归档、内容分析 → 显示文档、预览渲染）是共享 Rust + 各自 UI，Windows 已经全部接上（`windows/src-tauri/src/api/routes/history.rs:28-40`、`routes.rs:461-465`、`lib.rs:754`）。
- 上游（从系统剪贴板把"第三方应用真正放进去的东西"读出来）只有 macOS 做了。macOS 走 CNA1 完整归档 + 派生格式 + QQ/微信专用适配；Windows 走固定白名单的 CNS1 快照，第三方应用私有格式既读不到，也没有"格式存在但未读取"这一事实可表达。
- 因此：**网页类图文（HTML + 公网图片）在 Windows 上已经接近对等；QQ / 微信 / 富文本附件这类需要原生适配的能力，Windows 目前为零。**

推荐顺序：先做取证（Phase 0），再做结构性接入（Phase 1–2），最后才做应用适配（Phase 4）。**Phase 4 的具体实现不能先于 Phase 0 的采样结果决定**——这是本文明确接受的边界。

## 2. 边界声明（本文按此边界制定）

1. 本文不主张 Windows 应当照搬 macOS 的 QQ 缓存授权模型。QQ 的 macOS 形态依赖 App Sandbox 容器路径（`macos/src-tauri/clipboard-helper.swift:166-191`）与 security-scoped bookmark，Windows 没有等价原语；Windows 侧必须以**实测到的剪贴板形状**为依据另做设计。
2. 本文不承诺 Windows 能达到与 macOS 完全相同的能力集。目标是对等：同类内容在两端得到同等级的"读到 / 读不到但有据可查 / 明确不支持"三态结论。
3. Phase 0 的结论（真实格式列表）决定 Phase 4 是否存在、以什么形态存在。本文为 Phase 4 只给结构与验收门槛，不给具体应用实现。
4. 现有 `docs/COMPOSITE-CLIPBOARD-S2-06-*.md` 的 QQ 现场证据只覆盖 macOS，不能外推到 Windows；`docs/COMPOSITE-CLIPBOARD-S2-06-MANUAL-ACCEPTANCE-2026-10-07.md:38` 已写明 helper 协议不能推广为 Windows 4。

## 3. 现状事实

### 3.1 macOS 链路（完整）

采集入口是 CNA1 归档，helper 会把**全部**广告格式记录下来，并生成派生表示：

| 能力 | 位置 | 说明 |
| --- | --- | --- |
| 完整格式枚举 | `macos/src-tauri/clipboard-helper.swift:810`（`readArchiveData`） | 先枚举所有 item 的所有 type 记录元数据（`:833-841`），再按优先级读字节；读不到记为 `Absent`/`Failed`/`TooLarge`，不是丢弃 |
| 文件选择判定 | `:58`（`isPureFileSelection`），在 `:819` 先于 item 上限应用 | 避免大文件选择被当成超限 |
| RTFD → HTML/Text 派生 | `:861-869` | `tailsync.rtfd-to-portable.v1`，成对原子准入 |
| TIFF → PNG 派生 | `:870-872` | `tailsync.tiff-to-png.v1` |
| 非静态图的静态封面 | `:877-886` | `tailsync.image-static-cover.v1`，GIF/WebP/APNG 等保留原件 + 有界封面 |
| QQ 消息 plist → HTML | `:160-162`、`:399-458`、`:892-907` | 识别 `dyn.ah62d4rv4gu8zk3psqrw067cbsv4he4pcsz4gny5ysmy0634ytf2gn`，把有序 plist 转成带图 HTML |
| QQ 图片缓存授权 | `:163-381`（`BEGIN/END QQ CACHE ACCESS`） | 容器路径校验、逐层 `O_NOFOLLOW`、有界读取、bookmark 持久化 |
| RTF/RTFD 逐 run 分析 | `:1018-1029`（`--analyze-rtf/--analyze-rtfd`）、`:663-744`（`analyzeRichText`） | 产出样式位、表格计数、附件 PNG 与 UTF-16 位置 |
| 富文本恢复为 RTFD | `:1031`（`--rtfd-from-html`） | 仅在 macOS 恢复路径使用 |
| 能力自描述 | `:1093-1096` | `CWH1 protocol=4 analyze=1` |

平台侧：`macos/src-tauri/src/clipboard.rs:905` → `:940` 读归档 → `:947` `from_archive` → `:1021/:1025/:1028` 存 `add_native_archive[_with_images]`。

### 3.2 Windows 链路（受限）

| 环节 | 位置 | 现状 |
| --- | --- | --- |
| 格式枚举 | `tools/clipboard-helper/src/windows.rs:166-270`（`snapshot`） | **固定白名单**，`:180-192` 只有 `CF_UNICODETEXT`、`CF_DIBV5`、`CF_DIB`、`CF_HDROP`、`HTML Format`、`Rich Text Format`、`PNG`、`org.tailsync.clipboard-source`。未调用 `EnumClipboardFormats`/`GetClipboardFormatName`，白名单以外的格式完全不可见 |
| 格式状态 | 同上 `:195-224` | 只有 `Captured`/`TooLarge`/`Failed`；不会写 `Absent` |
| item 数 | 同上 `:266` | 恒为 `1` 或 `0`，从不表达多 item |
| 派生格式 | `tools/clipboard-helper/src/windows.rs` 全文 | 不产生任何 `DerivedFormat`；Windows 侧也没有 `NativeArchive`（`grep NativeArchive windows/src-tauri/src` 无结果） |
| DIB → PNG | 同上 `:228-252` | 这是唯一的内联转换，且是"同一格式的另一种编码"，不是派生表示 |
| RTF 分析 | `tools/clipboard-helper/src/analysis.rs:32-37` | `--analyze-rtf` 可用（共享 `scan_rtf`）；`--analyze-rtfd` 明确返回"需要 AppKit helper" |
| 能力自描述 | `tools/clipboard-helper/src/windows.rs:391` | `CWH1 protocol=2 analyze=1` |

平台侧：`windows/src-tauri/src/clipboard.rs:810` → `:850` `from_native_capture` → `:1002` `add_native_snapshot`（legacy 投影，不是归档）。

### 3.3 共享层的平台开关

| 位置 | 行为 |
| --- | --- |
| `shared/rust-core/src/composite/mod.rs:157` / `:313` | 两条转换入口：`from_native_capture`（单快照）与 `from_archive`（含派生/角色/多 item） |
| `shared/rust-core/src/composite/mod.rs:202-218` | 出现 `public.file-url` / `CF_HDROP` 即判 `Files` 或 `NativeOnly`——**不做任何文件解析** |
| `shared/rust-core/src/composite/mod.rs:219-221` | 多 item → `UnsupportedItems`（随后落 `NativeOnly` 归档） |
| `shared/rust-core/src/composite/mod.rs:222-233` | 有 `com.apple.flat-rtfd` 但无 `org.tailsync.rtfd-converted` → `NativeOnly` |
| `shared/rust-core/src/composite/mod.rs:395` | 微信 Qt 图片投影要求 `archive.platform == 1` |
| `shared/rust-core/src/composite/qq_projection.rs:26` | QQ 投影要求 `platform == 1` |
| `shared/rust-core/src/composite/qt_image.rs:1` | 注释即"observed in WeChat for macOS" |
| `shared/tailsync-protocol/src/native_policy.rs:28-34` | `windows_publishable` 只认 6 个名字 |
| `shared/rust-core/src/db/composite.rs:2012-2021` | legacy 存储按 `legacy_storable` 过滤格式 |
| `shared/rust-core/src/composite/restore.rs:17-23`、`:247-252` | 归档恢复按平台强校验，`platform` 不匹配直接拒绝——**Windows 不能重放 macOS 归档，反之亦然** |
| `shared/platform-clipboard-composite.rs:197-205` | `read_archive()` 直接拒绝 `platform != 1` |
| `shared/platform-clipboard-composite.rs:771` | `HELPER_PROTOCOL_VERSION`：macOS 4 / 其他 2 |

### 3.4 已经对等的部分（不要重做）

- **网络图片归档**：`tailsync_runtime::automatic_image_archive` + `resource_archive::ReqwestTransport` 与平台无关，Windows 已在 `lib.rs:626-628` 启动。
- **内容分析 → 显示文档**：`tailsync-runtime/src/content_analysis.rs`、`document_preview.rs`、`history_display.rs` 全共享，Windows 已注入 `ClipboardNativeAnalyzer`。
- **图片可用性三态**：`ImageAvailability::{Available, MissingResource, MissingSource, ExternalReference, Unsupported, PixelBudget}`（`shared/rust-core/src/composite/content_analysis.rs:99-107`）两端共用。
- **前端渲染**：Windows `src/preview/renderers/` 与 macOS `HistoryPreviewDocumentView.swift` 消费同一契约，缺图占位两端都有。

**结论：下游不欠账。差距集中在"系统剪贴板 → 原生记录"这一段。**

## 4. 差距清单

| # | 差距 | 影响 | 归属阶段 |
| --- | --- | --- | --- |
| G1 | Windows 无归档，只有 legacy 快照 | 无法表达"格式存在但未读"、多 item、派生来源，任何第三方适配都缺少事实基础 | Phase 1 |
| G2 | 格式白名单硬编码 | QQ/微信/Office 等私有格式不可见，连诊断都不可能 | Phase 2 |
| G3 | 无派生能力（RTFD、静态封面、非 PNG 图片） | 富文本附件、GIF/WebP 只能 native-only 或整体失败 | Phase 2/3 |
| G4 | 多 item 恒折叠为 1 | 多图消息、混合选区被压成单条 | Phase 2 |
| G5 | 无 QQ/微信等应用适配 | macOS 有、Windows 无 | Phase 4（待取证） |
| G6 | 设置项缺失 | Windows 无"第三方应用图片"分组（`windows/src/i18n/*.json` 中 `thirdPartyImages` 计数为 0），而 macOS 有（`SettingsStorageSection.swift:58-62`） | Phase 5 |
| G7 | 无 Windows 侧验收样本 | 无法证明任何一条对等 | Phase 0/6 |

## 5. 分阶段方案

### Phase 0：Windows 剪贴板形状取证（先做，且必须先做）

**目标**：拿到 Windows 上 QQ、微信、企业微信、钉钉、飞书、Teams、Word、Chrome、资源管理器复制时的真实格式列表与字节事实。

**做法**

1. 新增只读诊断命令（不进产品路径）：在 `tools/clipboard-helper` 加 `--dump-formats`，用 `EnumClipboardFormats` + `GetClipboardFormatNameW` 输出每个格式的名字、大小、`IsClipboardFormatAvailable`，不解析内容、不落盘正文。
2. 输出严格限定：名字、字节数、是否可用、前 16 字节十六进制（仅用于识别结构，如 `dyn.ah62…`、`{00000000-…}` 之类的私有格式标识）。
3. 用现有工具链执行：`windows/scripts/clipboard-owner-test.ps1` 已经是"持有剪贴板 + 固定时长"的脚手架，可作为取样对照。
4. 每个应用每个动作一份样本，记录应用版本、Windows 版本、格式集合、是否存在 `FileGroupDescriptorW` / `FileContents` / CEF 私有格式 / 私有 plist 等。

**门槛**：至少拿到 QQ、微信、企业微信、Word、Chrome、资源管理器六类的格式集合。缺任何一类，Phase 4 对应部分保持 UNKNOWN。

**产出**：`docs/WINDOWS-CLIPBOARD-SHAPE-EVIDENCE-<date>.md`，只记格式结构，不记内容。

### Phase 1：Windows 接入 CNA1 归档路径（最高杠杆）

这是唯一一个**不改同步线协议、不改历史 schema、不改共享转换语义**就能补上 G1 的结构性改动。它确实需要提升 helper sidecar 协议号（见第 6 节），但影响面止于本机 helper。

**做法**

1. helper 增加 `--read-archive`，输出 `platform = 2` 的 CNA1（`shared/tailsync-protocol/src/native_archive.rs`）。Phase 0 之后可以只填白名单 + 采样到的关键格式，但格式状态必须完整：`Captured` / `Absent` / `Failed` / `TooLarge` 都要能表达。
2. `shared/platform-clipboard-composite.rs:197` 的 `read_archive()` 放开平台限制：现在硬要求 `platform == 1`，改为按目标平台接受 1 或 2。
3. 仿 `macos/src-tauri/src/clipboard.rs:905-1028`，在 `windows/src-tauri/src/clipboard.rs:810` 把 `from_native_capture` + `add_native_snapshot` 换成 `from_archive` + `add_native_archive[_with_images]`。
   - 注意 `capture_retry::matches_snapshot` 用的是 `archive.original`（macOS 写法 `:942`），Windows 现写法需要同步。
   - `retained_bytes` 计算要像 macOS `clipboard.rs:979-985` 一样把 `derived` 计入。
4. 保持 `CompositeCapture::FilesFallback` 语义不变：`from_archive` 对纯文件选择返回 `Files`（`mod.rs:202-218`），Windows 的 legacy 文件管线继续兜底。
5. 保留现有 legacy 路径作为 helper 不健康时的回退；`set_helper_health` 已经在 `windows/src-tauri/src/lib.rs:486-499` 做前置探测。

**风险与对策**

- 存量数据库：`add_native_archive` 要求 identity schema（`db/composite.rs:1757`）。Windows 现在的 `production_migration_policy()` 在 helper 健康时已是 `CompositeAllowed`（`db.rs:134-140`），所以 v13 可达成；但**旧库用户第一次升级**时会出现"同一条历史，旧记录只有 legacy 投影、新记录有归档"的并存状态。这与 macOS 早期升级同构，不需要新迁移，但验收要点名。
- 跨平台恢复：`restore.rs:247-252` 会拒绝 `platform` 不匹配。**这是正确行为**，Windows 归档不能回放到 macOS，反之亦然。Phase 1 不要试图放开，只在 UI 上保证"恢复原件"对异平台走便携兼容路径（`RestoreSelection::PortableCompatibility`）。

**验收**：Windows 上复制一张 PNG、一段 HTML、一个纯文件选择，三者分别落成 archive / archive / FilesFallback，历史里能看到 `archive_version = 1`；helper 关闭时退回 legacy 且不报错。

### Phase 2：格式枚举与多 item

**做法**

1. helper 改用 `EnumClipboardFormats`，把未知格式按 `opaque` 规则有界读取（上限沿用 `native_policy::OPAQUE_LIMIT = 4 MiB`，总量沿用 `NATIVE_LIMIT`）。
2. 输出真实 `items` 数，不再恒为 1。`from_native` 对多 item 会返回 `UnsupportedItems`（`mod.rs:219-221`），Windows 侧要像 macOS 一样落 `NativeOnly` 归档而不是丢事件（macOS 分支在 `clipboard.rs:1080-1120`）。
3. 未读取的格式写 `Absent` 而不是省略——这正是 QQ 检测所依赖的事实（`qq_projection.rs:8-11` 的 `deferred_image_descriptor`）。
4. 检查 `windows_publishable`（`native_policy.rs:28-34`）：归档存储不受它限制，但它决定"能否原样回放到剪贴板"。Phase 2 之后要重新评估是否需要放开（`CF_DIB`/`CF_DIBV5` 的合成规则见 `tools/clipboard-helper/src/windows.rs:312-330` 的 R5-07 注释，不要重复踩）。

**门槛**：Phase 0 的每个样本，helper 输出的格式集合必须与 `--dump-formats` 一致。

### Phase 3：派生能力下沉

**做法**

1. 把 macOS helper 的"派生"概念搬到 Windows helper：`DerivedFormat { item, name, source_name, converter, bytes }`，converter 名保持全局唯一（已有常量见 `shared/tailsync-protocol/src/native_archive.rs:18-20`）。
2. Windows 需要的派生：
   - **非 PNG 位图 → 静态封面**：`CF_DIB`/`CF_DIBV5` 已在转 PNG；GIF/WebP 若出现在白名单外，Phase 2 之后才谈。
   - **EMF/WMF → PNG**：Word/Excel 剪贴板的常见形态，需 GDI+ 或 `image` crate（`shared/rust-core/Cargo.toml:16` 已有 `jpeg`/`webp` feature，但**不含** EMF/WMF；要新增依赖须走独立决策）。
   - **RTFD**：Windows 无等价物，`--analyze-rtfd` 继续明确拒绝（`analysis.rs:35-37`），不要伪造。
3. 派生必须原子准入（成对成功或成对放弃），并计入 `NATIVE_LIMIT`——照抄 macOS `:861-869` 的成本核算写法。

**门槛**：`from_archive` 在 Windows 归档上对"有 RTF 附件"和"有静态封面"两种形状返回可发布便携包，且原件仍在 `original` 中。

### Phase 4：第三方应用适配（依赖 Phase 0 结论）

**结构性要求（与具体应用无关）**

1. 适配只允许在 helper 内、且只做"把该应用放进剪贴板的私有表示转成 HTML + 文本 + PNG"。和 macOS 一样，**适配器不得访问任意路径**：QQ 只允许读单条消息里被明确引用的图片（`clipboard-helper.swift:384-385` 的注释即此约束）。
2. 每个适配器必须能被关闭，且关闭时不得读取任何缓存（`clipboard-helper.swift:363-366` 的做法）。
3. 平台投影开关：`qt_image::matches` 与 `qq_projection` 目前硬绑 `platform == 1`。若 Windows 采样出现同构形状，应把判定改为"按形状 + 平台允许列表"，而不是复制一份 Windows 专用模块。
4. 缺图必须留原位占位（`qq-missing-image:N` 是 macOS 的写法），不允许静默缩图数量——`content_analysis` 的 `ImageAvailability` 已支持这种表达。

**明确不做（除非 Phase 0 证明必要）**

- 不解析 QQ 的 NT 数据库、不读聊天正文、不枚举账号目录。
- 不为任何应用写进程注入、钩子、UI Automation 抓取。
- 不为 Windows 引入与 macOS 不平等的权限模型（例如要求管理员权限）。

**门槛**：逐应用给出"读到 / 读不到但有据 / 不支持"三态结论与样本；没有样本的应用保持 UNKNOWN，不得以"应该可以"闭合。

### Phase 5：设置与文案

1. 若 Phase 4 产出任何需要用户授权的适配（如某个应用要读本地缓存目录），在 Windows 设置里加同构分组。macOS 的参照是 `SettingsStorageSection.swift:32-68`（折叠标题 + QQ 开关 + 微信说明行）；Windows 对应位置是 `windows/src/pages/settings/SettingsHistorySection.tsx`。
2. 若无需授权（适配完全基于剪贴板字节），**不要**为对等而虚构设置项——只在说明文本里写清支持范围。
3. 文案同步进 `windows/src/i18n/{en,zh-CN}.json`；当前两个文件里第三方相关键计数为 0。
4. `settings.schema.json` 目前没有第三方相关字段，新增设置须先改 schema 再生成。

### Phase 6：验收

1. **单元/接缝**：helper 形状测试（照 `tools/clipboard-helper/tests/`）、`from_archive` 对 Windows 归档的投影测试、`restore` 的跨平台拒绝测试。
2. **原生**：Windows 真机跑 `windows/scripts/build-composite-helper.ps1` + `package-windows.ps1 -CompositeClipboard`（见 `windows/README.md`），记录 helper 协议号（Phase 1 后应升到 3 或更高，并同步 `HELPER_PROTOCOL_VERSION`）、包路径、SHA256。
3. **双端**：macOS ↔ Windows 各方向各一次，覆盖文字、HTML+图、纯图、纯文件、多 item。
4. **禁止**：以 macOS 上的宿主测试、交叉编译、`portable-check` 代替 Windows 原生结论（`windows/README.md` 已明示）。

## 6. 依赖与版本影响

| 变更 | 是否需要独立决策 |
| --- | --- |
| helper protocol 2 → 3+ | 是。`platform-clipboard-composite.rs:771` 与 `tools/clipboard-helper/src/windows.rs:391` 必须同步；旧 helper 会被判为 `VersionMismatch` 并停用组合剪贴板（`lib.rs:486-499`），属预期行为但需在发布说明写明 |
| CNA1 `platform = 2` 落地 | 否。`native_archive.rs:70` 已允许 `platform <= 2`，`restore.rs:17-23` 已把 2 映射到 `RestoreTarget::Windows` |
| 新增图片解码依赖（EMF/WMF 等） | 是。会影响 `deny.toml`、包体积与许可 |
| 设置 schema 新增字段 | 是。须走 `scripts/generate-settings.mjs` 生成链路 |
| 历史 schema | 否。v13 已具备 identity 表，Phase 1 直接可用 |

## 7. 不做的事

- 不改共享的 `from_archive` / `content_analysis` 语义去"迁就" Windows。差距应在 Windows 侧补齐，而不是把 macOS 的能力降到最小公倍数。
- 不做跨平台归档回放。`restore.rs:247-252` 的拒绝是对的，异平台走便携兼容路径。
- 不把"Windows 看起来没问题"当作证据。没有 Phase 0 样本，Phase 4 就是空的。

## 8. 建议的下一步

1. 立刻可做：Phase 1。它不依赖 Phase 0 的结论，且能把 Windows 从"legacy 投影"提升到"归档事实"，是后续一切的前提。
2. 与 Phase 1 并行：Phase 0 的 `--dump-formats`（只读、不进产品路径），用于决定 Phase 4 是否成立。
3. Phase 2 之后才评估 Phase 3 的依赖引入。
4. Phase 4/5 的排期等 Phase 0 结论文档落地后再定。
