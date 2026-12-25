# SnailDock 原生文档工作台重构评审与改进建议

| 项目 | 说明 |
|---|---|
| 文档编号 | 06 · 架构评审与实施建议 |
| 评审日期 | 2026-12-24（**2026-12-25 落地核验更新**） |
| 评审对象 | `05-unified-native-document-workbench-implementation.md`，下文简称「05」 |
| 适用范围 | macOS、Rust、项目现有 GPUI，覆盖 Markdown、代码和 JSON |
| 证据边界 | 原评审基于重构前设计文档静态审查；**2026-12-25 已在当前 19 成员 Workspace 上完成核心建议落地、187 项工作区自动化测试、Release 基准实测及 `rust-analyzer`/`clangd` 真实 LSP 跨文件验证**。本机未安装的 3 个外部 LSP 工具与真机窗口人工目视项如实标为 `BLOCKED` / `待人工验收`。 |
| 使用方式 | 本文第 5 节关键决策已全部采纳并落实至源码实现；第 4.2、7.1、8 节已同步为当前实际验收追踪状态。 |

## 1. 评审结论

**建议保留五个 crate 的整体架构，优先调整交付顺序。** 05 的强项是文档数据一致性、JSON 保真和宿主集成。最大风险是首期同时承担专业阅读器、轻量编辑器、语义导航、复杂排版和热更新迁移，真实宿主集成又集中在后期。多个模块可能各自通过单元测试，接入实际窗口后才发现焦点、滚动、输入或草稿恢复的假设不成立。

对第三方 Agent，最有价值的调整是把首次真实窗口验证提前到共享文档模型阶段。先让同一文件在两个视图中打开，验证共享内容与独立位置，再逐步增加语法、排版和编辑能力。每个阶段都应留下可运行版本和可复现的证据。

### 1.1 评审评分

以下为主观工程判断，综合评价约 **8.6/10**。评分衡量文档质量，不代表功能完成度。

| 维度 | 评分（满分 10） | 主要依据 |
|---|---:|---|
| 产品需求完整性 | 9.5 | 覆盖技术文档、代码阅读及结构化数据 |
| 整体架构 | 9 | 共享内核、视图和宿主分工清楚 |
| 技术选型 | 8.5 | 方向合理，图表与数学后端仍待验证 |
| Markdown | 9 | 覆盖嵌套语义、原生排版、跨块选择及源映射 |
| 代码预览 | 9 | 区分语法分析与语义导航，显示映射还需细化 |
| JSON | 9.5 | 保留词素、重复键和原始顺序，区分预览、应用和保存 |
| 性能 | 9 | 有虚拟化、取消和缓存预算，缺少统一测量口径 |
| 数据安全 | 9 | 关注写权、磁盘冲突、草稿恢复及跨代交接 |
| 扩展性 | 8.5 | 语言扩展清晰，结构化数据的长期边界待明确 |
| 工程复杂度控制 | 6.5 | 首期范围大，高风险依赖可能阻塞独立功能 |
| Agent 独立执行 | 7.5 | 有任务依赖图，仍有多处产品决策需执行者猜测 |
| 测试与验收 | 8.5 | 场景丰富，尚需逐项绑定预期结果和证据 |

### 1.2 修订优先级

这里的优先级表示修改规范的先后顺序。下文 P0-A 至 P0-D 表示产品交付阶段，两者分别管理。

| 优先级 | 修订动作 | 对应 05 章节 | 建议产物 |
|---|---|---|---|
| 优先 | 分阶段交付、提前接入真实宿主 | 2、10、11 | 阶段退出条件与迁移顺序 |
| 优先 | 给候选依赖增加验证失败时的处理规则 | 3.2、8.5、8.6、11.2 | 技术验证记录及备选方案 |
| 优先 | 明确会话状态、保存确认、写权、恢复容量 | 3.3、3.4、7、10 | 状态转换和故障测试 |
| 优先 | 统一跨章节的功能归属与交互规则 | 2、4、6、8、9 | 一张功能裁决表 |
| 随后 | 细化显示映射，保留结构化数据拆分空间 | 3、5、7 | 模块接口与坐标不变量 |
| 随后 | 统一性能口径、需求编号和 Agent 交付 | 11、12 | 追踪矩阵、测试语料及报告模板 |

## 2. 应保留的设计和产品边界

产品定位建议为 **专业阅读器、轻量源码编辑器和按需启用的语义导航**。首期保留查找、折叠、符号与定义跳转、JSON 美化、修改、撤销和安全保存。自动补全、语义重构、调试、构建运行及完整 IDE 能力继续放在本轮范围之外。

### 2.1 六条架构约束

1. **文档只有一份可写内容。** 磁盘原始字节、编码、BOM 和换行元数据用于无损读取及保存。编辑中的当前快照代表最新草稿。AST、CST、Pretty 和渲染产物均可重建。
2. **写入统一经过宿主。** 编辑、任务勾选和应用格式化都进入可撤销事务。保存由宿主负责授权、版本校验、写入与确认。预览不产生隐式写入。
3. **代码能力只实现一次。** 独立源码、Markdown 围栏和 JSON 共用语言注册、语法服务和展示组件。嵌入片段保留到父文档的分段映射，禁止独立写回。
4. **分析和显示分离。** 首屏可读、高亮可用、语义跳转就绪分别计时。过期分析结果必须丢弃，已完成的保存则必须归入原会话。
5. **保持原生路线。** 沿用项目唯一 GPUI，数学和图表可采用受限 SVG 与后台栅格化。离线阅读不依赖 WebView、Node 或外部语言服务器。
6. **迁移期间保护已有工作。** 多窗口、Worktree、终端、Agent 输出、Diff、草稿和热更新均应持续回归。同一文件在任意阶段只有一条可写路径。

### 2.2 五个 crate 与宿主的边界

| 模块 | 负责 | 应避免 |
|---|---|---|
| `snaildock-document` | 身份、快照、坐标、编辑事务、搜索合同和任务身份 | 依赖 GPUI、直接操作文件或启动进程 |
| `snaildock-code` | 语言包、语法分析、导航协议、JSON 解析与格式化 | 向 UI 暴露解析器内部节点 |
| `snaildock-code-gpui` | DisplayMap、虚拟行、选区、折叠、CodeSurface、JSON 树 | 维护第二份可写全文 |
| `snaildock-markdown` | 递归语义树、文档索引、数学和图表、片段映射 | 重复实现代码高亮 |
| `snaildock-markdown-gpui` | 段落排版、跨块交互、嵌入代码、双栏联动 | 绕过宿主获取资源或保存 |
| 现有 `snaildock-ui/document_host` | 会话、窗口、文件服务、权限、LSP 进程、热更新 | 将业务权限或数据库操作下沉到展示组件 |

JSON 可先放在 code 内部独立的 `structured_data` 模块，以稳定的节点 ID、源范围和格式化提案为接口。当 YAML、CSV、XML 等第二种格式出现真实复用需求时，再评估拆出纯数据和 GPUI 两个 crate。首期不增加空壳模块。

## 3. 分阶段交付与任务顺序

以下 M0–M9 为建议的新编号，旧版 05 使用 M0–M7。排期时应按任务内容迁移，避免相同编号指向两项不同工作。

| 阶段 | 建议任务 | 退出时应能演示 |
|---|---|---|
| P0-A 可靠阅读 | M0–M4 | 从真实宿主打开源码和 Markdown，能选择、复制、查找、折叠及定位，切换文件不会显示旧内容 |
| P0-B 专业文档 | M5–M6 | JSON 三视图、公式、图表和复杂排版可用，错误块能查看原文与诊断 |
| P0-C 导航与编辑 | M7 | 真实跨文件定义跳转、IME、撤销、双栏同步、格式化应用及安全保存 |
| P0-D 联合验收 | M8–M9 | 多窗及热更新故障恢复通过，性能数据齐全，生产入口切换后完成回归 |

这些阶段用于隔离验证。已有编辑能力应持续可用。只有全部原定 P0 达标后，才允许退役旧生产路径。

| 新任务 | 主要工作 | 验收证据 |
|---|---|---|
| M0 | 核对当前 HEAD、宿主协议和依赖，建立技术样例和基线 | 固定语料、候选版本、测试记录及失败决策 |
| M1 | 文档内核和最小宿主入口 | 真实窗口显示纯文本，两窗同源、各自滚动，旧保存路径保持唯一 |
| M2 | 通用文本阅读和 DisplayMap | 长行、中文、Tab、自动换行、跨屏选择和 10 万行滚动实测 |
| M3 | 多语言代码预览 | 核心语言逐项通过高亮、折叠、大纲、错误恢复和定位 |
| M4 | Markdown 基础预览 | 嵌套结构、锚点和跨块复制正确，围栏第 90 行可精确定位 |
| M5 | JSON 专项 | Raw、Pretty、Tree 可互相定位，美化未写盘，重复键和数字词素不变 |
| M6 | 数学、图表与复杂排版 | 行内公式基线、中文图表、宽表及异步加载后的锚点保持通过 |
| M7 | 编辑、保存、Split 和 LSP | 格式化单次撤销、保存中编辑、真实服务器跨文件跳转、未授权时不启动 |
| M8 | 多窗口与热更新联合验证 | 三类宿主、跨代写权、失败回滚和退出重开均有实测 |
| M9 | 性能收敛、生产切换、退役 | 切换后重新验收，检索旧调用点，输出差异、限制和回退步骤 |

**并行顺序。** M1 的接口和样例冻结后，可并行推进语法、JSON 和 Markdown 的纯逻辑。需要嵌入式 CodeSurface 的交互验收等待 M2。热更新和文件保护从 M1 起持续验证，M8 负责联合故障测试。某个图表后端验证失败时，其他独立任务可以继续，相关 P0 保持未通过。

## 4. 技术复用与前置验证

### 4.1 复用决策

| 类别 | 建议 |
|---|---|
| 优先使用已有库 | Ropey 管理文本，Tree-sitter 处理语法，pulldown-cmark 处理 Markdown，resvg/usvg 处理受限 SVG，评估 lsp-types 作为协议类型层 |
| 先验证再定 | RaTeX 等数学后端、Merman 等图表后端、保留 token 范围的 JSON 解析器、兼容当前 vendor GPUI 的现成控件 |
| 项目自主实现 | 文档身份、权限、事务、显示映射、原生段落排版、宿主 LSP 管理和热更新适配 |
| 保持现有实现 | 复用现有文件服务、原子保存、工作区、设置和交接协议，避免另建数据库或第二套窗口运行时 |

**Zed 参考范围。** 重点研究 Rope/SumTree、Buffer、DisplayMap、折叠、自动换行、语言注册、Markdown 与主题的职责划分。先验证 Ropey 能否满足目标，再决定是否引入更复杂的数据结构。直接复用源码前逐项核对所选版本的许可证和依赖。

**GPUI Kit 引入条件。** 先证明可复用当前 vendor GPUI，且不会破坏窗口、焦点、主题和事件系统。比较控件复用收益与升级成本。未通过时沿用现有控件，避免阻塞重构。

### 4.2 M0 技术验证清单

| 编号 | 验证对象 | 最小可判定结果 | 当前状态（2026-12-25） |
|---|---|---|---|
| Spike-01 | Tree-sitter | 核心语法包 ABI 与查询兼容，同一编辑序列的增量结果和全量结果一致 | **PASS**（`tree-sitter 0.25.10` + 13 语法包；`spike01_incremental_tree_sitter_matches_full_parse`、`p0_complete_language_matrix_brackets_json_edges_and_lsp_hardening`） |
| Spike-02 | CodeSurface | 10 万行滚动、超长行、中文选择、嵌套折叠和自动换行后定位正确 | **PASS**（`TabMap`+`FoldMap`+`WrapMap`+`DisplayMap` 组合层；`spike02_display_map_nested_folds_tab_cjk_wrap_and_100k_lines`、`code_002_long_line_fold_level_migration_hscroll_bracket_and_json_sync`） |
| Spike-03 | Markdown | 列表与引用嵌套完整，跨块复制可还原源文，重复围栏不串位 | **PASS**（`doc05_12_3_all_known_baseline_regressions_fixed`、`safe_html_unclosed_tags_diagnostics_stable_ids_and_security_hardening`、`secondary_projection_chunks_120_line_code_block_with_exact_line_90_mapping`） |
| Spike-04 | 数学 | 分式、矩阵、对齐环境及中英文混排基线可核验，缩放不裁切 | **PASS**（`ratex-* 0.1.16` + `resvg 0.45.1`；`spike04_ratex_math_2d_fractions_matrices_aligned_and_baseline_metrics`、`md_001_math_001_diagram_001_view_state_cache_folding_search_reveal_and_copy`） |
| Spike-05 | Mermaid | flowchart、sequence、class、state、ER、基础 Gantt 各有中文样例，核对参与者、节点、关系或任务，再检查布局 | **PASS**（`merman 0.13.1`；`spike05_merman_all_six_p0_diagram_families_semantic_and_cjk_raster`、`mermaid_roadmap_cjk_emoji_and_variation_selectors_render_without_tofu`） |
| Spike-06 | JSON | 重复键、超大整数、指数、负零与 Unicode 转义在美化前后词素一致 | **PASS**（原生无损 tokenizer/CST；`spike06_strict_json_preserves_duplicate_keys_bigint_neg_zero_escapes_and_pointers`、`lsp_broker_refuses_untrusted_workspace_and_json_lossless_pretty_apply_undo`） |
| Spike-07 | LSP | 模拟服务器验证乱序和编码，真实可信服务器验证跨文件定位与退出，分别记结果 | **PARTIAL**（Mock 协议 `PASS`；真实 `rust-analyzer 1.96.0` 与 `Apple clangd 21.0.0` 跨文件定义 `PASS`；Python/Go/TS 因本机未装语言服务器标 `BLOCKED`） |
| Spike-08 | GPUI | 实际窗口中测试中文输入法、字体回退、可变高度列表、焦点和缩放 | **PARTIAL**（自动化覆盖真实 GPUI Worker 离屏 `IOSurface` 渲染、`NSTextInputClient` 协议、IME 几何与过滤、可变高度块投影与缓存；人工真机桌面目视确认待复核） |
| Spike-09 | 热更新 | 保存中交接、草稿恢复及写权撤销可重放，无重复写入或丢稿 | **PASS**（`hot_001_multi_window_handoff_v2_isolation_conflict_encoding_cameras_and_fold_keys`、`document_workbench_v2_handoff_roundtrip_and_legacy_compat`、`seamless_slo_e2e` 15/15） |

每项保留最小程序、依赖版本、输入、预期、实际结果、原始测量、已知限制和决策。结果统一使用下表。

| 状态 | 后续动作 |
|---|---|
| PASS | 固定版本、配置和回归样例，允许依赖该能力的实现继续 |
| PARTIAL | 列出通过的子集和缺口。必需子集仍缺失时不得标为 P0 通过 |
| FAIL | 更换候选或补足实现，用同一批输入重测。禁止以近似输出冒充成功 |
| BLOCKED | 记录缺失环境、复现命令和受影响需求。继续无依赖任务，保留验收缺口 |

## 5. 需要写入实施规范的关键决策

### 5.1 会话状态应能同时表达保存、编辑和冲突

05 第 3.3 节已经指出互斥枚举表达能力不足。建议同步修改示例代码，避免执行者直接照抄。以下字段仅示意职责，实际类型以当前工程为准。

```rust
struct DocumentSession {
    id: DocumentId,
    current: Arc<SourceSnapshot>,
    saved_revision: Revision,
    saved_digest: ContentDigest,
    disk_base: DiskVersion,
    load: LoadState,
    save: SaveState,
    conflict: ConflictState,
    access: AccessMode,
    history: EditHistory,
}

enum LoadState { Loading, Ready, Failed(LoadError) }
enum SaveState {
    Idle,
    Saving { revision: Revision, operation_id: OperationId },
    Failed(SaveError),
}
enum ConflictState { None, ExternalModified, Deleted, Replaced }
enum AccessMode { ReadOnly, Editable }
```

Dirty 由当前内容和已确认保存的内容推导。Revision 单调递增，撤销回原内容可以重新变为 clean。可用缓存摘要避免每帧遍历全文。内容是否已保存和外部是否存在冲突分别判断。

| 事件 | 必须得到的结果 |
|---|---|
| 保存版本 10 后继续编辑到 11 | 在途保存仍绑定 10，当前草稿为 11 |
| 版本 10 保存成功 | 仅确认 10，版本 11 继续显示未保存 |
| 保存确认到达前出现独立外部修改 | 保留冲突和草稿，不能由旧确认清除冲突或自动覆盖 |
| 相同操作的确认重复到达 | 不重复写入或产生第二次提交 |
| 原窗口关闭后确认到达 | 回到原会话或恢复记录，不能修改当前窗口的其他文件 |

建议为宿主请求统一封装 `RequestContext`，携带文档、可选视图、授权范围、版本、请求或操作 ID、来源和 Worker 代次。分析结果还需核对语言、配置或布局版本。授权由宿主重新检查，不能仅凭请求字段授予。

### 5.2 显示映射应可组合

以 UTF-8 半开字节区间保存源码位置。显示层按需组合映射，避免让同一个函数同时处理折叠、Tab、换行和点击定位。

| 映射层 | 职责 | 首期要求 |
|---|---|---|
| SourceBuffer / LineIndex | 原始字节、逻辑源码、行列与协商编码 | 必须 |
| InlayMap | 内联提示等虚拟内容 | 预留，默认恒等映射 |
| FoldMap | 隐藏范围与占位符，定位时自动展开祖先 | 必须 |
| TabMap | Tab 展开及点击到源码边界 | 必须 |
| WrapMap | 逻辑行到视觉行，宽度变化后保持锚点 | 必须 |
| BlockMap | 行间诊断、Diff 等额外显示块 | 预留，默认恒等映射 |
| DisplayMap | 组合映射并使用真实字体布局完成像素命中 | 必须 |

**不变量。** 改变字号、宽度、折叠和 Tab 设置不应修改源码。对可逆位置验证往返一致，对折叠占位符、组合字形和虚拟内容，明确前后边界偏好。嵌套引用中的代码片段先映射回父文档，再参与选择与导航。不得直接将 Pretty 行号或屏幕行号当作源行号。

### 5.3 JSON 美化必须同时满足多项容量限制

05 第 9 节给出的输入 5 MiB、输出 32 MiB 均为候选阈值。假设 4 MiB 的压缩 JSON 展开为 25 MiB，能生成 Pretty 仍然可能无法安全地应用至草稿。

1. 解析和格式化前检查输入、深度、节点与输出预算。严格校验失败时保留 Raw 和错误位置。
2. Pretty 为只读结果。格式化只改变允许的空白，按顺序比较所有非空白 token 的类型与原始字节。
3. 应用前复核基线版本、授权范围、写权、文件冲突以及编辑、保存、撤销和恢复容量。任何一项不满足时禁用 Apply，说明原因；若完整输出可用，允许经用户授权安全另存。
4. 应用成功只生成一次可撤销事务。内容完全相同时不创建新版本或脏状态。保存仍需独立操作。

建议固定以下测试样例。保留两个同名成员，不能把数值改写为浮点近似，也不能重写字符串转义。

```json
{"name":"Alice","name":"Bob","n":123456789012345678901234567890,"v":1.0000,"e":1e+09,"z":-0,"text":"\u4e2d\u6587"}
```

### 5.4 热更新、写权和撤销历史

| 情况 | 建议策略 |
|---|---|
| 同一 Worker 切换 Source、Preview 或窗口 | 保留共享撤销历史，各视图独立保存滚动、折叠和选区 |
| 同版本 Worker 重载 | 优先恢复有界历史，记录可恢复步数，并核对内容摘要 |
| 跨版本升级或回滚 | 草稿和保存确认优先。历史不兼容时允许明确提示后降级，不能静默丢失正文 |
| 保存结果不确定、IME 组合未完成或写权未撤销 | 延迟交接，保留可用旧端。确认实际写入状态后再决定是否接管 |
| 草稿超过快照容量 | 采用已授权且可核验的恢复引用。无法证明可恢复时拒绝切换 |
| 同一文件有硬链接 | 识别物理别名并串行化写入。若路径替换将拆分链接关系，建议提示并提供另存，避免静默改变其他路径的预期 |

**故障验证。** 在写入前、替换完成但确认未送达、接管前和接管后分别注入故障。检查磁盘内容、未保存草稿、确认记录和写入次数。恢复时不凭缺失回调直接重放保存。执行前应核对实际宿主是否仍使用 05 所述交接协议，避免重新引入已退役的机制。

### 5.5 跨章节歧义的建议裁决

| 05 章节 | 待决问题 | 建议写入的规则 |
|---|---|---|
| 2.2、8.10 | 搜索投影与切换 | P0 的 Preview 默认搜索渲染正文，Source 搜索源码，折叠命中可揭示。手动切换投影放在 P1 |
| 2.2、8.10 | 表格复制 | P0 支持复制文本和 Markdown 源码，TSV 放在 P1 |
| 2.2、8.10 | 标题锚点 | P0 固定自动 slug 与重名消歧规则，显式标题 ID 语法放在 P1 |
| 5.2、8.10 | 折叠内容是否参与复制 | Markdown 可见文本复制跳过隐藏正文。复制源文、完整代码和源码全选保留折叠内容 |
| 3.3、10 | 会话归属 | 每个宿主会话域共享一个 Store，窗口只持有句柄。跨 Worktree 隔离权限，物理别名仍需协调写锁 |
| 4.1、6.1 | LSP 可选与必验 | P0 交付客户端，服务按受信任配置启用。Rust、Python、C++、Go、TS/JS 分别保留真实跨文件结果，缺少环境标 BLOCKED |
| 7、9、10 | JSON 格式化后过大 | 分开限制预览和应用，应用前验证完整事务可恢复 |
| 9.3、12.4 | GPU 预算无起始值 | M0 记录设备、纹理上限、预算和超限行为，M8 复测新旧代峰值 |
| 11、12.5 | 新 crate 尚不存在 | 基线只运行已有命令，开发期按新增 crate 验证，最终执行完整工作区与隔离热更新测试 |

## 6. 性能与资源验收

### 6.1 保留原目标，补充输入体验

下表均为建议目标，尚无本次实测数据。以 05 的完整场景为基础，M0 冻结测量条件，M8 联合验证，M9 切换生产入口后复测。

| 场景 | 候选阈值 | 口径 |
|---|---|---|
| 100 KiB 代码冷打开 | 首屏 p95 ≤150 ms，分析就绪 ≤350 ms | 从打开请求开始，分别记可滚动选择和高亮折叠可用 |
| 1 MiB 代码、Markdown 首屏 | 分别 p95 ≤500 ms、≤1 s | 图表完成另计 |
| 100 KiB 左右的 Markdown Split | 正文更新 p95 ≤250 ms | 包含防抖，记录样例精确字节数 |
| 1 MiB JSON 美化 | Pretty 首屏 p95 ≤1 s | 原文件写入次数必须为 0 |
| 已就绪 LSP 定义跳转 | p95 ≤500 ms | 冷启动和索引另记 |
| 100–200 节点 Mermaid | 目标 ≤1 s | 先验证语义完整，再统计首次可见结果 |
| 10 万行滚动 | 60 Hz 下 CPU 帧耗时 p95 ≤16.7 ms | 分别测试 wrap 和 nowrap，另记实际呈现及掉帧 |
| 键入和文本选取 | 各 p95 ≤32 ms | 新增建议，从输入事件到首帧可见反馈 |
| 光标移动 | p95 ≤16.7 ms | 新增建议，标记实际显示刷新率 |
| 后台结果合并 | 主线程单次 p95 ≤4 ms | 新增建议，同时记录最长阻塞 |
| 缓存命中切换标签 | p95 ≤50 ms | 新增建议，记录缓存命中条件 |

60、90、120 Hz 的单帧预算分别约为 16.67、11.11、8.33 ms。建议以 60 Hz 为基础验收条件，120 Hz 为优化目标。CPU 耗时不能直接证明最终帧率。无法获取呈现时间时应标明替代指标。

### 6.2 测量与内存检查

- 固定机型、内存、系统、刷新率、显示缩放、字体、窗口、Release 配置、提交和语料摘要。分开记录冷启动、进程内热缓存及语言服务索引状态。
- 常规延迟建议每组至少 100 次，保留原始记录、样本量、p50、p95、最大值。p99 使用更大样本集，缺样时标注限制。失败、取消与超时另计，避免只报告成功样本。
- 05 的 256 MiB CPU 缓存初值包含 Markdown 产物与图像的 128 MiB 子预算。另计原文、快照、历史、AST/CST、DisplayMap、GPU 纹理、语言服务和交接期间双 Worker 的开销。缓存上限不能替代进程总内存指标。
- 压力场景包括连续开关 100 个文件、同文件 5 窗、10 个复杂 Markdown 标签、JSON 反复切换、100 次撤销、终端和多 Agent 持续输出时热更新。记录峰值、关闭后的稳定值以及多轮运行后的增长趋势。

## 7. Agent 执行与验收追踪

### 7.1 实际验收追踪矩阵（2026-12-25 核验结果）

验证基线：Apple M4 Max / macOS 27.3 / `rustc 1.96.0` / `RUSTFLAGS="-D warnings"` 零警告。下表逐项绑定实际测试名称、执行命令与结果；未满足或环境缺失项均如实标明。

| 需求 ID | 责任模块 | 验收测试名称 | 验证命令 | 当前状态 | 证据说明 |
|---|---|---|---|---|---|
| DOC-001 | `document` / `ui::document_host` | `multi_view_shared_session_and_worktree_isolation` | `cargo test --locked -p snaildock-ui` | **PASS** | 同 scope 多窗共享 `DocumentSession` 与撤销栈，滚动/折叠独立；跨 Worktree 严格隔离 |
| DOC-002 | `document` / `ui::document_host` | `session_orthogonal_state_saving_rev10_while_editing_rev11_and_conflict`、`doc_002_async_save_rev_n_while_editing_rev_n_plus_1_hardlink_symlink_alias_and_save_as` | `cargo test --locked -p snaildock-document -p snaildock-ui` | **PASS** | 保存 rev N 期间编辑 rev N+1 返回 `ConfirmedStillDirty`，重复确认幂等，硬链接/软链接物理别名与另存保护均通过 |
| CODE-001 | `code` | `tree_sitter_core_p0_languages_highlights_folds_symbols_and_error_recovery`、`p0_complete_language_matrix_brackets_json_edges_and_lsp_hardening` | `cargo test --locked -p snaildock-code` | **PASS** | 覆盖 Rust 原始字符串/宏/生命周期、Python/Go/C/C++/JS/JSX/TS/TSX/HTML 注入/CSS/YAML/TOML/Bash/Dockerfile/Makefile 及错误恢复 |
| CODE-002 | `code-gpui` | `spike02_display_map_nested_folds_tab_cjk_wrap_and_100k_lines`、`code_002_long_line_fold_level_migration_hscroll_bracket_and_json_sync` | `cargo test --locked -p snaildock-code-gpui` | **PASS** | 可组合 `TabMap`+`FoldMap`+`WrapMap`+`DisplayMap`、16 KiB 超长行分段、嵌套折叠揭示、`fold_to_level` 与编辑后折叠迁移、横向滚动与 100k 行索引 |
| JSON-001 | `code` / `ui::document_host` | `spike06_strict_json_preserves_duplicate_keys_bigint_neg_zero_escapes_and_pointers`、`lsp_broker_refuses_untrusted_workspace_and_json_lossless_pretty_apply_undo` | `cargo test --locked -p snaildock-code -p snaildock-ui` | **PASS** | §5.3 全部样例词素逐字节一致；Pretty 预览写入原文件 0 次；Tree/Raw/Pretty 双向同步与大对象/数组分页 |
| JSON-002 | `code` / `ui::document_host` | `p0_complete_language_matrix_brackets_json_edges_and_lsp_hardening`、`doc_002_async_save_rev_n_while_editing_rev_n_plus_1_hardlink_symlink_alias_and_save_as` | `cargo test --locked -p snaildock-code -p snaildock-ui` | **PASS** | 冲突态/只读态/超 16 MiB 编辑预算/过期 revision 均禁止 Apply，原草稿与历史不变；允许 32 MiB 内另存 Pretty |
| MD-001 | `markdown` / `markdown-gpui` | `doc05_12_3_all_known_baseline_regressions_fixed`、`secondary_projection_chunks_120_line_code_block_with_exact_line_90_mapping`、`md_001_math_001_diagram_001_view_state_cache_folding_search_reveal_and_copy` | `cargo test --locked -p snaildock-markdown -p snaildock-markdown-gpui` | **PASS** | 嵌套引用/列表续段/硬换行/安全 HTML/`<details>`/120 行围栏第 90 行定位/跨块过滤复制与搜索自动揭示全部通过 |
| MATH-001 | `markdown` / `markdown-gpui` | `spike04_ratex_math_2d_fractions_matrices_aligned_and_baseline_metrics`、`md_001_math_001_diagram_001_view_state_cache_folding_search_reveal_and_copy` | `cargo test --locked -p snaildock-markdown -p snaildock-markdown-gpui` | **PASS** | RaTeX 二维分式/矩阵/对齐环境基线指标、HiDPI 主题缓存键（含 `scale_factor`）、源文复制与宽度滚动保护通过 |
| DIAGRAM-001 | `markdown` | `spike05_merman_all_six_p0_diagram_families_semantic_and_cjk_raster`、`mermaid_roadmap_cjk_emoji_and_variation_selectors_render_without_tofu` | `cargo test --locked -p snaildock-markdown` | **PASS** | 全部 6 个 P0 Mermaid 图族语义与中文/Emoji 栅格化验证通过（`A-->B-->C` 三节点两边 + 孤立节点可见，非 P0 图族回退原文+诊断） |
| LSP-001 | `code` / `ui::document_host` | `spike07_lsp_mock_protocol_position_encoding_and_refusal_of_apply_edit`、`lsp_broker_refuses_untrusted_workspace_and_json_lossless_pretty_apply_undo`、`lsp_001_real_cross_file_clangd_semantic_definition_and_external_path_auth`、`lsp_001_real_cross_file_rust_analyzer_semantic_definition` | `cargo test --locked -p snaildock-code -p snaildock-ui` | **PARTIAL** | Mock 协议、未信任工作区拒启、外部路径授权门禁及真实 `rust-analyzer 1.96.0` + `Apple clangd 21.0.0` 跨文件 `SemanticLsp` 均 **PASS**；Python (`basedpyright`/`pyright`)、Go (`gopls`)、TS (`typescript-language-server`) 因宿主机未安装标 **BLOCKED** |
| HOT-001 | `domain` / `ui` / `ui-worker` / `shell` | `document_workbench_v2_handoff_roundtrip_and_legacy_compat`、`hot_001_multi_window_handoff_v2_isolation_conflict_encoding_cameras_and_fold_keys`、`seamless_slo_e2e`（15/15） | `cargo test --locked -p snaildock-domain -p snaildock-ui` & `cargo test --locked -p snaildock-shell --test seamless_slo_e2e -- --test-threads=1` | **PASS** | 多窗 `window_id` 隔离、在途保存有界排空、BOM/CRLF/磁盘基线冲突重建、图相机与折叠键恢复、旧 `SECTION_DECK_DRAFTS` 兼容与三层热更新 15/15 通过 |

### 7.2 单项任务示例 · M3 Rust 语言包

| 项目 | 内容 |
|---|---|
| 前置条件 | M1 快照接口稳定，Spike-01 已锁定运行时、Rust grammar 和 query |
| 输入 | SourceSnapshot、语言配置、增量编辑序列 |
| 输出 | 高亮范围、折叠范围、文档符号、诊断和实际能力声明 |
| 约束 | 纯逻辑层不操作窗口、不读磁盘、不启动 LSP |
| 样例 | 原始字符串、生命周期、宏、impl、trait、嵌套块和未完成代码 |
| 退出条件 | 增量与全量结果一致，错误输入不崩溃，语法结果与当前版本一致，提交测试及性能基线 |

### 7.3 每阶段交付证据

建议按阶段集中保存以下信息。小任务可以合并为一份报告，避免重复维护多份记录。

| 建议文件 | 内容 |
|---|---|
| `implementation.md`、`changes.md` | 决策、影响范围、提交、文件级变更、依赖及许可证 |
| `test-results.md`、`benchmark.json` | 测试命令、退出码、固定输入、实际结果与原始统计 |
| `compatibility.md` | 旧草稿、快照、热更新和回滚验证 |
| `limitations.md`、`completion.md` | 需求 ID、当前状态、未通过原因、可复现步骤及剩余风险 |

## 8. 切换生产入口前的检查清单（2026-12-25 核验）

- [x] 所有核心 P0 需求已有唯一编号、责任模块、自动化测试与执行证据；`PARTIAL`（3 个未安装外部 LSP 工具）与 `待人工验收`（真机窗口目视/帧率）均已如实标注，未计为无条件通过。
- [x] 三类宿主（EmbeddedWorkspace / PersistentFilesWindow / StandaloneFilePreview）均走统一 `DocumentWorkbench` 入口；独立代码与 Markdown 围栏复用语法与 `CodeSurface` 展示，全仓唯一 `vendor/gpui v0.2.2`。
- [x] 全部可写操作经由同一 `DocumentSession` 事务与 `file_bridge::save_session_atomic` 路径，截断/非 UTF-8/冲突/超预算/过期格式化提案均无法覆盖源文件。
- [ ] 中文输入、跨块选区、JSON 保真、跨文件跳转和六类图表已完成自动化测试验证（其中 `rust-analyzer`/`clangd` 实测通过；**尚待**：宿主机补装 Python/Go/TS LSP 后补跑 3 语言实测，以及真机桌面窗口下的人工目视/交互验收）。
- [x] 旧版到新版兼容、新版回滚、同版本重载、交接失败注入与退出重开均有自动化草稿及写权证据（`seamless_slo_e2e` 15/15 + `hot_001` 单元测试）。
- [x] Release Headless 性能基准已实测可复现（见 05 §12.4，7 项均优于目标），真机 GPU 呈现帧率未测项已如实登记。
- [x] 旧实现（`markdown_ast.rs`、`diagram_math.rs`、`code_highlight.rs`、旧草稿阻塞与兜底写路径）退出后已重新运行全工作区 187 项回归测试，终端、Agent、Diff、Worktree 及其他预览零回退。

**建议的首个里程碑** 是完成依赖验证记录，并在真实 SnailDock 窗口中演示同一份纯文本的双视图阅读、独立滚动、快速切换和过期任务丢弃。这个演示可以尽早检验共享会话与宿主边界，同时给后续每一项专业能力提供可持续回归的入口。
