# SnailDock 研发型原生 Markdown 模块设计规范

> 状态：架构设计草案（实施已由 [05-unified-native-document-workbench-implementation.md](./05-unified-native-document-workbench-implementation.md) 统一落地）。日期：2026-12-24。适用项目：SnailDock macOS / Rust + GPUI，功能和内部结构不以旧版 Markdown 代码为约束。
>
> 本文是目标架构与开发验收依据；[02 原生预览审查](02-markdown-preview-refactor.md) 保留为历史问题与回归输入，不是要求逐项修补旧实现的命令。决定重建时，以本文为主。

> 联合设计补充：[04 原生代码阅读器与统一文档预览架构](04-native-code-preview-design.md) 将本文拟定的通用源码模型、代码高亮与代码块 GPUI surface 抽出共享，相关依赖方向、语言注册和 CodeSnippet 合同以 04 为准；数学、Mermaid、Markdown 语义和文档交互继续以本文为准。

## 1. 核心决策

### 1.1 产品定位

这是面向软件研发、算法研发、科研和技术管理人员的**本地技术文档工作台**，不是聊天消息渲染器，也不是通用网页容器。用户可以用它日常阅读、编写、查找、复制、审阅、同步浏览代码、数学公式、流程和架构说明；要能直接消费 AI Agent 生成的技术文档，而不要求写者为了适配预览器改写 Markdown。

最重要的产品原则按优先顺序是：

1. **可信表达**：不改写公式含义，不漏画图节点或关系，不吞掉嵌套文档内容。
2. **流畅阅读**：10 KB–1 MiB 的常见研发文档打开、滚动、缩放、查找流畅。重任务不能卡住 Agent 工作台。
3. **源文件保真**：Markdown 源码是文档唯一事实来源，始终可见、可编辑、可复制；视图状态和渲染对象可以重建。
4. **完整交互**：预览不只是显示图片，正文、表格、代码、公式和图表有统一选择、导航、缩放及错误提示。
5. **原生与可演进**：Rust 解析和排版，GPUI 组件/自定义 Element 与 Metal 绘制；禁止 WebView、HTML 页面渲染、JS/Node/浏览器作为公式或图表运行时。生成 SVG 作为被动矢量资源及必要的原生 raster 路径允许。任何新语法不应要求修改整个渲染器。
6. **充分利用项目能力**：与 Worktree、文件预览、多窗口、主题、快捷键、草稿、保存冲突及三层热更新统一，但不让 Markdown 核心依赖这些业务。

### 1.2 一个模块，不是新的应用或守护进程

建议重建为两个独立 library crate：`snaildock-markdown`（解析、文档模型、纯 Rust 扩展、导出及缓存策略）和 `snaildock-markdown-gpui`（原生视图/交互）。仅由 UI Worker / 旧诊断 Direct 模式的 UI 库调用。默认不增加 App、IPC 服务、JS 运行环境或常驻进程。必要时可将复杂计算放到限流后台线程；若将来确实需要故障隔离，可追加受控按需 helper，但不得让其成为基础渲染依赖。

先做到可靠的 **Source / Preview / Split** 三视图，以及轻量的编辑辅助。所见即所得的富文档编辑、实时多人协作、浏览器级 HTML/CSS、全 TeX 文档编译、执行代码块不是首版范围。将它们定义为明确的未来扩展，而非半实现的承诺。

## 2. 产品能力规格

P0 = 研发日用版本的发布门槛；P1 = 完整日用体验的后续完善（不影响 P0 内容正确性）；P2 = 扩展，不影响基础文档语义。任何未支持特性都必须保留可读源码并提供明确诊断，不能静默误渲染。

| 能力域 | P0 必备能力 | P1 完善 / P2 扩展 |
|---|---|---|
| Markdown 基础 | CommonMark：标题 H1–H6、段落、粗体、斜体、转义、硬/软换行、代码、分割线、列表（嵌套/起始编号/宽松项）、引用（嵌套）、链接、图片、引用式链接 | 定义列表、扩展标记按方言启用 |
| 技术文档 | GFM 表格及列对齐、删除线、任务列表、GitHub Alert、脚注双向跳转，自动目录与锚点、相对文件链接 | YAML front matter 属性面板、显式标题 ID、跨文档引用与反链 |
| 代码 | fenced / indented block、语言识别、常用语言语法高亮、行号开关、软换行/水平滚动、复制完整源码、超长代码按需展开 | 代码块内查找、源文件行号跳转、折叠区域、Diff 识别；不自动执行代码 |
| 数学 | 行内与块级 LaTeX、分式、上下标、根式、积分、矩阵、cases、对齐环境、希腊符号、算子、常见字体；按正确 baseline 布局；复制 LaTeX 源文 | 公式编号、交叉引用、受限宏、SVG/PNG 公式导出、结构化编辑可选 |
| 图表 | Mermaid flowchart、sequence、class、state、ER、架构常用子图/方向/样式；基础 gantt；完整节点/边/标签、多语字体、主题；适应窗口/缩放/平移/查看源文/错误定位 | pie、mindmap、journey、gitGraph、C4、architecture/其他开放能力，在兼容性测试后逐个启用；未来通过同一扩展接口接入 DOT/Graphviz 等纯 Rust 兼容后端，不引入 JS、Java 或浏览器运行时；导出 SVG/PNG、可选概览导航 |
| 表格 | 对齐、多行内容、长内容合理换行或水平滚动、可复制、超大表格虚拟化；不默默截行/列 | 表格选择、复制 TSV、列宽调整、固定表头、排序（仅视图、不改变源文） |
| 阅读 | 连续选择跨块正文、多块复制（纯文本/Markdown）、文档内搜索、命中高亮、前后跳转、目录同步、锚点跳转、返回上一处、折叠代码/章节（不修改原文） | 按可见文本/源码搜索切换、命令面板导航、阅读统计按 AST 正文统计 |
| 编辑 | 源码编辑、撤销/重做、中文 IME、括号/围栏辅助、快捷键、保存/另存、左右分栏、选中区域互相定位；仅修改源码 | 表格/链接/公式/图表插入工具、格式化（用户显式操作、可预览差异）、自动补全与诊断，P2 所见即所得 |
| 资源 | 本地图片及 SVG、相对路径/工作树语义、图片尺寸预算、灯箱、点击加载远程图片、失效清晰提示；文档链接打开现有预览 | 导出 HTML（静态安全内容）、PDF/图片、资源清单；与系统分享/打印联动 |
| 工作台 | 主工作区 / 独立文件窗口 / 单文件预览共用同一套模块；主题、字号、分栏、只读、草稿、磁盘冲突与热更新状态 | AI 流式 Markdown 消息、只读内嵌文档、项目级搜索与索引复用同一内核 |

### 2.1 界面信息架构

```text
[文件路径 / Worktree] [只读·已保存·未保存·冲突] [Source | Split | Preview]
[目录开关] [查找] [字号 - / +] [代码换行] [导出] [...]
┌──────────┬─────────────────────────────────────────────────────┐
│ 目录     │ Preview: 可选中文本、公式、图表、表格、代码         │
│ H1~H6    │ 或 Source: 带语法高亮、行号、可定位的 Markdown 编辑器│
│ 折叠     │ 或 Split: 左 Source / 右 Preview，共享文档修订       │
└──────────┴─────────────────────────────────────────────────────┘
[字数/阅读时间] [源码行列] [渲染状态、可定位诊断]
```

预览优先，选择任意文本可复制；代码块工具条至少语言、行数、换行、复制、展开；图表工具条至少适宽、100%、缩放、复制源码、查看错误；公式单击可显示/复制原文。工具条不改变内容布局或在滚动时抖动。压窄面板时单列显示而非裁掉宽图，代码/图表/表格各自独立水平滚动，不应拖着整篇文档横向移动。默认显示宽度是阅读可读性配置，支持宽屏和正常正文窄栏。

### 2.2 明确方言与容错

- 默认 CommonMark + 明确选取的 GFM 扩展 + Math + Mermaid 扩展。固定解析器版本、方言版本和兼容测试样例。
- 数学支持 `$...$` / `$$...$$` 与 `math`、`latex`、`katex` fenced block。面向 AI 文档，按扩展规范支持 `\\(...\\)` / `\\[...\\]`。后两者如果库不提供，使用有源码位置映射的词法扩展处理，不对整篇做全局正则替换；不在代码、转义、链接 URL 或 HTML 字面块中识别公式。孤立美元、货币（如 $5）、未闭合公式保留文本。用文档方言测试界定歧义策略，不能把任意美元成对内容全当公式。
- HTML 不执行。P0 对常见安全语义（br、strong、em、sup/sub、details/summary 等）可转换为已知原生节点；未实现的 HTML 显示字面源码或显式折叠警示。禁止 iframe、script、事件属性、外链样式和任意 CSS 布局。原始 Markdown 不变。
- 代码语言和 diagram info string 统一解析，可支持 `mermaid title=...` 等受限属性，但未知属性不得被解释成命令。语法未知 → 原始源码；图表解析失败 → 明确“未渲染” + 行列诊断 + 重试；部分解析不允许以完整图的名义成功。
- 大文档可显示部分且有“已加载 N/M、继续加载或打开源码”说明，原始文件/复制不能截断。通过资源预算防止 OOM，不把上限当作语法限制。明确当前预览的修订版本，防止编辑中把旧内容当成新版。

## 3. 技术架构及依赖约束

### 3.1 分层架构

```text
snaildock-ui（ProjectDeck / 独立文件窗 / 单文件预览 / 将来 AI 消息）
                    │ 申请文档、能力、命令；接收事件
                    ▼
snaildock-markdown-gpui
    ├─ DocumentView / SourceEditorAdapter / SplitController
    ├─ VirtualLayout / TextLayout / Selection / Search / Navigator
    └─ GpuiRenderAdapters / Theme / Accessibility
                    │ 只读快照 + 可取消后台任务
                    ▼
snaildock-markdown（无 GPUI / AppKit / 平台 UI 依赖）
    ├─ source & document（版本、行索引、AST、映射、诊断）
    ├─ parser & dialect（CommonMark/GFM，扩展注册）
    ├─ render model（通用排版输入、资源请求、绘制产物）
    ├─ engines（math、mermaid、highlight；可替换）
    ├─ search & index（文本投影、命中、TOC/anchor）
    ├─ jobs & cache（预算、代际、缓存键）
    └─ export（可选静态输出）
                    │ 请求 host 能力，不能擅自执行 I/O
                    ▼
HostAdapter（项目根、文件服务、授权、保存、设置、主题、热更新适配）
```

依赖原则：core 不依赖 snaildock-ui、runtime、shell、muxd、cored、storage；GPUI adapter 只依赖 core 和项目唯一的 vendor/gpui；HostAdapter 在 snaildock-ui 实现，复用现有通用服务。引擎不得反向依赖文档 UI。输入缓冲若需要复用当前通用 TextInput/Rope 组件，应将通用部分提取至独立共享库或 via host adapter 传入，不能创建 ui crate 的循环依赖。文档与终端业务无直接耦合。

建议目录（内部先用 module，不为每个小组件新增 crate）：

```text
crates/snaildock-markdown/
  src/lib.rs
  src/source/{snapshot,line_index,edit_map}.rs
  src/model/{document,block,inline,range,diagnostic}.rs
  src/parser/{commonmark,dialect,extension,normalize}.rs
  src/engine/{math,mermaid,highlight,resource}.rs
  src/index/{outline,anchor,search,text_projection}.rs
  src/render/{artifact,metrics,request}.rs
  src/jobs/{scheduler,cache,budget}.rs
  src/export/
  tests/{conformance,regression,stress}.rs
  fixtures/
crates/snaildock-markdown-gpui/
  src/{view,controller,host,theme,editor_adapter}.rs
  src/layout/{text,block,virtual_list,anchor}.rs
  src/element/{paragraph,code,table,math,diagram,image,quote}.rs
  src/interaction/{selection,search,links,zoom,split}.rs
  tests/
crates/snaildock-ui/src/
  markdown_host.rs         # 与当前业务对接的窄适配层
  # ProjectDeckView 仅选择并挂载 Markdown 视图，不负责其内部 AST 和排版
```

以上为模块边界建议，不要求每个小文件都存在。首版应避免过度抽象和拆分。公共 API 只暴露必要数据模型、控制器及事件；私有细节后续可自由调整。

### 3.2 技术选型建议及验证

| 层 | 首选 | 替代 / 限制 |
|---|---|---|
| 文档语法 | [pulldown-cmark 0.13](https://docs.rs/pulldown-cmark/0.13.6/pulldown_cmark/struct.Options.html)，offset iterator 生成事件和源码范围；用栈构建递归 AST | comrak 可作为参考；不依赖解析器内部 AST 作为公共模型，不自行从零实现 Markdown |
| 源码编辑 | 项目已有 Ropey、通用输入编辑组件或独立 SourceEditorAdapter | 复用能力而非复用旧 Markdown 专属编辑模型 |
| 代码高亮 | [syntect](https://github.com/trishume/syntect) 原生 Rust、可选 fancy-regex；输出 token/span，不生成 HTML | 后续按语言引入 tree-sitter，复用解析状态、增量语法；不直接引入完整代码 IDE |
| 公式 | [RaTeX](https://github.com/erweixin/RaTeX) / [ratex-svg](https://docs.rs/ratex-svg/latest/ratex_svg/)，从数学语法生成布局和 SVG/display list | 可替换为 latex-rust 等；不是完整 TeX 文档编译。需要保留 ascent/descent/advance，公式内容正确是第一位 |
| 图表 | [Merman](https://github.com/Latias94/merman) 纯 Rust 解析、布局、SVG；优先兼容 GPUI/SVG 的 native compact 方案 | [mermaid-rs-renderer](https://github.com/1jehuang/mermaid-rs-renderer) 可对照；支持族及版本以实测清单为准 |
| SVG | [resvg/usvg](https://github.com/linebender/resvg) 受限解析与后台栅格化（必要时）；首期允许光学等价、正确分辨率位图 | GPUI vector/path 可逐步接管公式和简单图元；不使用浏览器 CSS/JS；明确过滤 foreignObject、外部资源 |
| GUI | 当前项目 `vendor/gpui` 0.2.2，StyledText、TextSystem、自定义 Element、canvas、ListState、paint_path/image | 不直接依赖需要不同 gpui-pre 版本的富文本框架，不强行升级项目 GPUI |

上述为候选依赖和集成方向，已核对文档但尚未在新模块中编译或实测。实施前用独立最小样测以下项目：数学 baseline、完整公式字体、自包含 glyph outline、复杂中文 graph、缩放清晰度、不同主题、图表原生 SVG 的文本/marker/clip/path、交互及耗时；锁定兼容的版本和 features，记录许可证、传递依赖、增量二进制体积、最低系统/Rust 版本、受维护状况。无网络环境可同时渲染公式和图表是架构门槛。若引擎不支持某个声明的 P0 语法，应更换或增强后端，而不是以假图通过。

## 4. 文档模型：语义、源码和视图三者分离

### 4.1 设计目标

- `SourceSnapshot` 持有原始 UTF-8/Rope，生成单调 Revision；原始 bytes、换行与编码信息保留，不能通过 AST round trip 还原源文。
- `DocumentSnapshot` 是同一 Revision 的不可变递归语义树，在后台构建，UI 只接受匹配文档身份和 Revision 的结果。
- `ViewProjection` 将语义树投影为适当粒度的布局行/块：代码分段、表格行、长段落等。投影是一次派生，不影响文档结构。渲染缓存不能成为源文真源。
- AST 节点使用半开 UTF-8 字节范围（`start..end`），同时记录内容范围和完整语法范围。行索引可转换行列、字节和 grapheme 边界，UI 选择不得切断 UTF-8、组合字符或 emoji。对转义和合并文本保留 piecewise 源码映射，不假设显示 UTF-8 等于源码偏移。
- 稳定 NodeId 是编辑前后逻辑对象身份，不是以当前行号或纯内容 hash 作为唯一 ID。同内容多个段落需区分。通过 edit map + 前后相邻匹配复用 ID，不能匹配时回到源码锚点。异步重算的 ID/范围与最新快照一致。

### 4.2 核心 API 示意（非最终 Rust 签名）

```rust
struct SourceSpan { start: usize, end: usize }
struct NodeId(u64);
struct Revision(u64);

struct DocumentSnapshot {
    doc_id: DocumentId,
    revision: Revision,
    source: Arc<SourceSnapshot>,
    blocks: Vec<Block>,
    outline: OutlineIndex,
    diagnostics: Vec<Diagnostic>,
}

struct Block { id: NodeId, span: SourceSpan, kind: BlockKind }
enum BlockKind {
    Paragraph(Vec<Inline>),
    Heading { level: u8, children: Vec<Inline>, anchor: String },
    Quote(Vec<Block>),
    List { start: Option<u64>, tight: bool, items: Vec<ListItem> },
    Code(CodeBlock),
    Table(TableBlock),
    Equation(MathSource),
    Diagram(DiagramSource),
    FootnoteDefinition { label: String, children: Vec<Block> },
    Alert { kind: AlertKind, children: Vec<Block> },
    Rule,
    Extension(ExtensionNode),
    Unsupported { raw_span: SourceSpan, reason: String },
}
struct Inline { span: SourceSpan, kind: InlineKind }
enum InlineKind {
    Text(String), SoftBreak, HardBreak, Code(String),
    Strong(Vec<Inline>), Emphasis(Vec<Inline>), Strike(Vec<Inline>),
    Link { target: LinkTarget, children: Vec<Inline> },
    Image(ResourceRef), Math(MathSource), FootnoteRef(String),
    Extension(ExtensionNode), Unsupported(SourceSpan),
}
```

这是示意，不必复制所有 String；实现优先共享原始 source/span，解析后的实体/转义另作紧凑文本投影。Link 与样式使用递归树/层叠 span，允许粗体 + 删除线 + 内嵌链接等组合。ListItem 持有多个子块，编号只按真正的条目变化；Quote/Alert 可嵌套；Table 保留 align、header、列与 row/cell source span。HTML 及未知扩展保留 source span。对于脚注、标题 ID、链接引用和宏等全局上下文，在解析完成后统一建立索引。

Source/Doc/Artifact 是不可变跨线程数据；GPUI Entity、Window、ListState、RenderImage 的主线程对象由 adapter 持有。不能将 GPUI 对象从后台线程直接跨线程移动或在 worker 缓存中持久化 GPU 纹理。

## 5. 扩展与渲染合同

### 5.1 解析及扩展注册

使用统一 dialect 配置及事件栈。内建数学、Mermaid、普通代码均是一级语义，不是临时替换字符串。可扩展解析/节点类型用受控注册表进行分发：

```rust
trait FenceExtension: Send + Sync {
    fn kind(&self) -> &'static str;
    fn recognize(&self, info: &FenceInfo) -> bool;
    fn parse(&self, source: SourceSlice, ctx: &ParseContext)
        -> Result<ExtensionPayload, Diagnostic>;
}
trait RenderBackend: Send + Sync {
    fn id(&self) -> EngineId;
    fn capabilities(&self) -> CapabilitySet;
    fn prepare(&self, request: RenderRequest, cancel: CancelToken)
        -> Result<RenderArtifact, RenderError>;
}
```

契约：注册表是编译期 Rust 实现，以 engine ID、schema/version 管理；不提供任意动态库、脚本 hook 或自动执行文档中的自定义代码。未知能力回退源码。不为了“所有内容走插件”而将普通段落分派到动态引擎。插件只需处理自己的节点，提供 source span、metrics/尺寸、语义标签、可选 hit region、诊断、导出/复制能力；不接触宿主窗口和文件服务。

```rust
enum RenderArtifact {
    MathLayout(MathLayout),    // metrics + glyph/path display list
    VectorSvg(ValidatedSvg),   // 被动自包含 SVG
    Raster(RasterData),        // 带已验证像素数的 RGBA / 有限格式
    HighlightedRuns(Vec<TokenRun>),
    Fallback { raw: SourceSpan, diagnostic: Diagnostic },
}
struct InlineMetrics { advance: f32, ascent: f32, descent: f32 }
```

布局/渲染请求必须携带文档 ID、Revision、NodeId、引擎与方言版本、约束宽度、字号/字体、主题、比例和预算。缓存可以复用相同源码的纯排版结果，但发布到 UI 必须满足当前版本和节点身份。不能只凭 hash 判定显示哪个节点。RenderArtifact 只代表正确准备的产物，不代表已经画在窗口上。

### 5.2 数学排版

真正的数学式布局分为 Parse → Math AST → box/layout → glyph/path draw。RaTeX 提供数学布局能力；初版用带字体轮廓的 SVG，必要时由 resvg 后台 raster，再由原生 GPUI Element 展示；进一步直接消费 display list 使用 GPUI 字形、quad、路径绘制。对常用 glyph 使用字体缓存，避免每帧提取矢量。

必须实现行内公式作为一个有 width/ascent/descent 的不可拆分行内对象；普通文字与公式共享各行的基线，段落高度取同一行最大的 ascent/descent，不能伪造 Unicode、用整段图片或以 flex 简单拼接导致换行不正确。公式宽于视口时保持可读，可水平滚动/切换块级查看；长块级公式支持对齐、缩放、复制和水平滚动，默认不裁断。色彩和字体来自主题/用户设置，缓存支持 Retina 缩放。源公式有 selection/hit test 的原子范围，初版不做字形内部光标，复制原文应可还原。

### 5.3 Mermaid 图表

Merman 负责“语法树/语义 → 布局/路由 → 稳定 SVG”。GPUI 负责文档布局、适宽、拖动、缩放、交互和真正在屏幕上绘制。不能手写边列表代替图，也不能假定支持所有 Mermaid.js 特性。

方案使用安全、可离线的 SVG profile，禁用 HTML labels/foreignObject 与任意 click 脚本；使用原生文本/字体轮廓或在不能等价渲染时回退。中英文混排需有字体回退及 text measurer 验收，标签不应被裁切。对于图表不受当前后端支持的语法（样式、交互、节点形状、布局等），显示明确诊断而不是无提示省略。只有所有必要节点与关系均被解释时才可标记成功。SVG 产物受控验证，支持保留视图 zoom/pan 作为 ViewState，切换源文后按同一 NodeId 与 artifact digest 重用相机状态。

测试重点：链式边、多重边、子图、环、分支、虚线及双箭头、状态/时序/类图/ER 标签、孤立节点、图中数学、长中文名称。图表不只是视觉快照，优先断言输入产生的节点及边语义正确，然后再检查布局不重叠、不超界；合法 SVG 输出仍不证明语义正确。

### 5.4 代码、表格、图片与图像后端

代码块 token range 与源码精确映射，跨行多行注释/字符串按同一高亮状态续算；不逐行独立猜测语法。将长代码块投影成虚拟子行/段，chunk 必有真实 source span 和持续高亮状态。代码复制包括隐藏部分，折叠不丢内容。内联代码使用等宽字体和真实文本宽度，避免额外空格被复制。

表格根据列对齐、最小内容宽与用户设定计算同一套列宽，所有行共享统一 geometry；宽表内滚动，表头稳定，多行单元格正确换行，行级虚拟化不能独立重新计算列布局。首版支持图文混合但对超复杂单元格设预算并提示。

图片资源先解析、授权/检查、取得尺寸，再由背景加载器受限解码。UI 立即渲染等比例占位，完成后只更新相关块高度并维护滚动锚点。SVG 图/普通图片可共享图像资源适配器，但校验策略和缓存键应区别文件/内嵌资源。对选区复制/导出不需要提前生成整篇大图。


## 6. 真正的 GPUI 文档排版与交互

### 6.1 文本排版不是 flex 拼图

普通文本由 GPUI TextSystem 塑形与换行；根据样式范围合成字体、前景/背景、强调、删除线和链接。公式、图片、小型组件作为 inline box 插入行排版，保有尺寸与基线。建议分成三个层级：

1. **BlockLayout**：给定内容宽度和主题，求段落/标题/引用/列表/代码/表格等块的高度、内边距、命中边界，并产生绘制输入。
2. **ParagraphLayout**：从富文本 run 和 inline box 构建行；测量文字及原子对象，考虑 Unicode line breaking、双向文本、grapheme、字体回退、混合基线、超长单词处理。普通文字优先复用 GPUI 的换行/塑形；含公式、行内图片的复杂段落由自定义 Element 进行 line composition，不能把每段 run 分隔成上下独立 div。
3. **InteractiveGeometry**：行框、glyph/cluster 的显示范围、映射到源范围的 hit regions、链接、选区、折叠状态。GPUI prepaint/paint 只消费当前已准备的布局和可见元素；不得在这里进行大规模解析、读文件、网络、公式排版或复杂图布局。

布局中的逻辑坐标与 GPU 物理像素分离。字体/缩放/窗口宽度变化使关联的 LayoutKey 失效，而 AST 不变。字体测量需要调用 GPUI 时，只在 UI 线程增量、按可见预算处理，纯排版核心与 SVG 等昂贵部分提前在后台做。首版不承诺脱离 GPUI 实现一套完整独立文本引擎。

### 6.2 可变高虚拟列表与稳定滚动

GPUI 的 `list/ListState` 已支持不同高度的虚拟列表（项目 vendor 源码可查 `vendor/gpui/src/elements/list.rs`），使用它作为首选。不能把整篇文档变成一棵巨型 div 树，也不能渲染到单张全页位图。对超大单块再进行二级投影，如 ParagraphLineGroup、CodeLines、TableRows，使单块过大时仍可按需布局和渲染。

- `LayoutItemId=(NodeId, part_id)`。缓存估算高度与实际测量值，变化用 splice/reset 的必要区域通知 ListState（必须使用当前 vendor API 验证），不能让不可见 item 高度自行变动却不通知列表。
- `ScrollAnchor=(NodeId, source_byte, offset_in_line_px)`。保存最靠近视口顶部的可见源码位置和局部偏移；重排、折叠、字号、窗口 resize、内容增删、图片加载时重新映射到新布局，补偿上述锚点之前的累计高度变化。
- 大量内容刷新批量提交，按可见区和 overscan 计算，一次 frame 的 UI 任务有预算。拖动窗口边缘时适当合并尺寸变化，最终准确布局。用户主动滚动优先于旧的异步恢复请求。
- 为渲染状态附 `Pending/Ready/Stale/Error`。后台更新期间保留上一份正确画面或带尺寸的占位；若正文正在编辑，显示“预览正在更新”。不得在一次失败后清空整个文档。

### 6.3 选择、查找、导航是统一的文档坐标系统

文档选区由 `anchor/focus` 两个逻辑位置（源 byte / node + affinity）表示，与当前可见 GPU 块无关。拖动越过虚拟块、自动滚动、Shift+方向键、Cmd+A、双击词、三击段落的统一事件在视图 controller 管理；绘制时由每个可见块计算与选区相交的部分。同样的 hit region 用于链接、查找和上下文菜单。禁止用独立组件各自模拟一个选择器，导致跨段复制断裂。

- 可以复制当前选区“可见纯文本”或“对应 Markdown 源码”，公式/图表视为一个原子选取对象，不把图的节点阅读顺序误作 Markdown；复制完整代码、公式、图表时直接使用对应精确 source span。表格可选复制 Markdown 或 TSV，折叠内容需明确是否包含。
- 搜索建立两种投影：源码投影用于精确语法/代码检索；可见文本投影用于日常读文档。处理 Unicode 大小写、文字跨 run、软换行、脚注以及代码匹配，返回所有命中范围和 Revision。没有匹配时显示空结果；上下箭头/Enter、Shift+Enter 可循环跳转，将目标块滚到可见区域并高亮活动结果。
- TOC H1–H6、自动/显式 anchor、重复标题 slug、脚注、相对文档跳转均基于统一索引。标题 ID 方言明确，支持文件名#anchor 与同文档#anchor，不丢失 fragment，使用已验证 URL/path。返回栈只存文档身份与简洁 anchor，不存 AST。源码行号定位应精确到对应 block/子行，不是粗略定位围栏头。
- 正文、代码、表格、公式、图表用原生 accessibility role/label/value/动作暴露，对图表提供可选文字描述和错误内容；键盘可操作工具条、查找和目录。不能以图像化替代文字可访问性。

### 6.4 源码编辑与 Split

SourceEditor 与 Preview 共享一份 DocumentSession 的 SourceBuffer，不复制第二份可写全文。编辑只经 SourceBuffer 应用可逆命令和 EditMap，产生 Revision。Preview 永不主动改写正文；勾选 task、格式化、插入图表等若能改变源文，也必须发出明确 edit command，检查权限、记录 undo、提供源 diff。SourceEditorAdapter 可用项目现有成熟通用输入组件，但需要补齐源码行布局、IME preedit、选择、行号、syntax token、水平滚动、软换行和 UTF-8 映射。输入法组合中文字未提交的 preedit 不纳入解析或源文持久化。

Split 允许两个方向的定位控制，每次只存在一个主动滚动源，带 monotonically increasing sync token 和 origin，防止 A 更新 B 后 B 再触发 A 的回环。编辑时光标行变更可以轻量定位现有 source map；实际预览同步等待对应 Revision，不能用刚过时的行范围强行跳转。只在用户启用同步时自动跟随，允许独立浏览预览。全篇或部分编辑提交由统一 undo/redo 管理，不在来回切换 Source/Preview 时清掉编辑历史。源与预览一同保留当前选择和不同滚动位置。

## 7. 异步任务、缓存和资源预算

### 7.1 编辑到显示的生命周期

```text
输入/文件变更
   -> 修改 SourceBuffer，增加 Revision
   -> 合并 parse request（建议 80–150ms 防抖）
   -> 背景执行完整语法解析（可取消）
   -> 索引/投影 + 按可见优先准备 math/diagram/highlight
   -> UI 校验 doc_id / revision / node_id / layout_key
   -> 按需更新 ListState/锚点，通知 GPUI
   -> 下一帧展示新的正确视图
```

首版优先完整正确解析一次，不要求第一天实现复杂增量 CommonMark。AST 解析较便宜，优化难点主要是重排、公式、Mermaid、高亮和资源解码；解析完成后按结构差异复用未变化节点和对应产物。未来若完整解析成为瓶颈，可替换为区间增量解析，但列表、引用定义、脚注、宏等文档级依赖必须显式失效；不能假定单段变更绝不影响其他段落。

任务优先级：用户可见 UI > 近视口预取 > 后台预渲染 > 导出。不同窗口公平调度；取消过时的待处理请求，正在执行的任务合作取消或由 deadline 限制，只准当前请求发布结果。不能靠 timeout 返回就假定重计算已经停止（第三方库不响应取消时用并发预算和节点/像素/深度限制控制，必要时后续隔离）。每一类作业有 bounded queue，拒绝重任务时显示可重试诊断，保留文件原文。关闭窗口释放订阅、任务和缓存引用，不遗留悬空 GPUI WeakEntity。

### 7.2 各级缓存

| 缓存层 | 内容 | 失效条件 |
|---|---|---|
| Source / AST | 文档快照、段落、节点索引 | 文档 ID + Revision/内容摘要 + parser/dialect 版本 |
| Semantic artifact | 数学 box/display list、Mermaid 布局、代码 token | 节点语义源码/宏或配置环境 + 引擎/语法版本；依赖字体测量则纳入字体、宽度 |
| Layout | 行布局、可见块高、命中区域 | AST 节点及 revision 映射、宽度、字体、字号、缩放、主题影响布局的部分 |
| Raster/GPU | 纹理、路径 | artifact identity、物理尺寸、device scale、像素格式、主题/字体及渲染后端版本 |
| Resource | 本地/远程图像内容和 dimensions | 规范化路径、文件版本/摘要或 HTTP validator、策略版本、授予权限的 scope |

同内容的纯计算产物可以跨视图共享（无隐私泄漏前提），ViewState/滚动/选择不能共享。文件资源缓存必须以隔离的 Worktree/根授权范围为键，防止错误复用另一项目的文件。LRU 按实际持有字节估算及上限分级淘汰，优先保留可见与焦点文档，不整表 clear，不无限累计；磁盘缓存默认仅存无敏感或经允许的内容，草稿及私有代码不作为公共持久缓存。日志仅记录计数、时间、节点类型与无敏感错误。

### 7.3 初始可执行预算（调优后固化）

下面是测试与保护参数初值，不是实测指标或对所有设备的承诺：

- 正常预览容量目标 ≥1 MiB，编辑正常容量至少 1 MiB；更大文件用资源预算、渐进式预览/按需打开，不悄悄截断或在截断文件上执行保存。大文件超出完整解析能力时明确受限显示并提供下载/原文，不承诺完整打开任意文件。
- 后台解析/排版并发初值共 2–4（根据 CPU、终端负载调整），复杂图表初始最多 1–2 并行。解析节点数、嵌套深度、公式宏展开次数、输入长度、图节点和边、SVG path 指令、资源像素数都有可配置硬上限，避免深递归和病态表达式；正常复杂文件不因一个破图无法阅读。
- 单资源初始最大 4096×4096 或约 16 MP，RGBA 不超过约 64 MiB；结合 vendor GPU 设备实际纹理限制，超出时切片或按需重渲染可见区域。整体 Markdown 资源/CPU 缓存建议初始上限 128 MiB，GPU 缓存独立预算，统计共享 Arc 引用避免重复估算；超预算需淘汰、降级或暂停后台工作，而不是丢正文。
- 初始对文字、图表、公式输入分别设置可测资源上限：示例 128 层嵌套、2000 个图节点/4000 边、数学源 16 KiB、图表源 256 KiB；这些只是试运行值，需以正常文档语料、病态输入和设备测试调整。禁止无边界递归、宏展开、下载或同步等待。预算撞限的块应保留源码以及明确诊断。
- 预渲染队列长度有限，持续 typing 时旧 Revision 可跳过，不积压几十份整篇文件。关闭/切换项目时取消非共享任务。对线程无法立即中止的后端单独限流，不能在 UI 上等待。

## 8. 与 SnailDock 的集成规范

### 8.1 集成对象与职责边界

当前项目有 ProjectDeckView 和三种 host 场景（EmbeddedWorkspace、PersistentFilesWindow、StandaloneFilePreview），通过 `current_deck_root()` 接入 active Worktree；已有 WorkspaceUiRestoreState、DeckDraftSnapshot、HandoffEnvelope 及主 Shell/Worker 架构。这些仅用于定义对接边界，不要求新模块保留旧 AST 或旧业务代码。

| 项目模块 | 应有的接口 | 责任归属 |
|---|---|---|
| ProjectDeck / File preview | open document / reveal source location / close / view mode | host 持有文件选择；Markdown 负责内部展示、编辑与语义定位 |
| Workspace / Worktree | 显式传入 project、canonical root、worktree ID、当前文件、readonly/capabilities | runtime 决定实际目标工作树，模块不提供 checkout、merge 或执行命令 |
| 终端 / Agent | 文件链接与行号打开；后续只读字符串/流式内容作为同一文档源 | Markdown 作为消费端，不依赖 PTY、Agent 编排、hook |
| 设置 / 主题 | 只读的 MarkdownTheme、font presets、zoom/width 等；用户变更回传 | host 保存配置，不创建独立全局 Settings 真源；单文档 view zoom 可与全局默认分离 |
| 文件 / 存储 | 打开/读资源、原子保存、检测磁盘版本、草稿锁、恢复 | host/契约只一个写路径；core 不自行写磁盘。复用系统安全写入及锁设施 |
| 三层热更新 | 按文档和窗口导出可版本迁移的数据快照；导入并恢复 | UI Worker 持有文档状态和临时缓存，Shell/cored 沿现有升级协议交接 |
| 图片/媒体/系统动作 | lightbox、打开文件、外部链接、剪贴板、文件选择、导出位置 | 统一 HostCommand/Response，不自行打开窗口、网络或系统程序 |

建议以狭窄的 HostAdapter 提供能力，例如：

```rust
// 接口示意，实际异步签名由项目 executor 规范实现。
struct OpenDocumentRequest {
    scope: DocumentScope,          // root + worktree + trust scope
    source: DocumentSource,        // File / InMemory(ReadOnly) / Stream(ReadOnly)
    reveal: Option<SourcePosition>,
    mode: ViewMode,
    capabilities: Capabilities,
}
enum HostIntent {
    OpenDocumentLink(LinkTarget), OpenExternalUrl(String),
    LoadResource(ResourceRef), ShowImage(ResourceId),
    Copy(ClipboardPayload), Save(SaveRequest), SaveAs(SaveRequest),
    RequestPermission(PermissionRequest), PersistViewState(ViewState),
}
// Host command response must carry operation/document identity.
enum DocumentEvent {
    RevisionChanged(Revision), DirtyChanged(bool), Conflict(DiskVersion),
    SelectionChanged(SourceSelection), AnchorChanged(ScrollAnchor),
    DiagnosticsChanged(Revision), SaveCompleted(SaveResult),
}
```

所有 HostIntent 请求携带文档/视图 ID、当前 revision、操作 ID 与来源，返回结果按该上下文校验，文件切换时不得把上一窗口保存或图片结果应用给新文档。共享抽象可放 core，但 GPUI 生命周期和 async 回调由 adapter 管；不把 App 的 Context/Coordinator 放进 core。Core 不知道 ProjectDeckView 的内部字段。

### 8.2 DocumentSession：文档真源、写权限和冲突

- 一份逻辑文档对应一个 DocumentSession：DocId、源 buffer、Revision、savedRevision、源磁盘版本、dirty、undo；每个窗口以 ViewId 持有自己的 view state，默认共用同一份只读快照。现有项目已采用多窗草稿锁，首版保留单写者规则，避免同时编辑两份 buffer。读同一文件的多视图收到 Revision 更新；未持有写锁的视图可选择请求写入权或另存，但不能直接覆盖。
- 文件身份用 host 规范化的 canonical path（存储稳定身份需要时附文件 ID、根/Worktree ID）；同一文件经过 symlink alias 打开，编辑锁应识别同一文件，而不同 Worktree 中相对路径相同的文件属于不同文档。文件 rename/move由 host 更新路径、授权和链接基准，不让 doc_id 变成误用原路径的保存请求。
- 写权限来自显式 scope、文件状态、用户操作、锁及当前 Worker Generation；Shadow/Standby 只能预热只读并延后持久化，不能另起绕过 cored/host 的文件写入路径。保存时校验目标仍在原授权范围、原始磁盘版本未被外部编辑改变；建议记录 bytes digest + size/mtime，避免只用 mtime。保存内容使用指定 Revision，修改发生在保存过程中时只能标记该 Revision 已保存，未保存更新继续 dirty。
- 保存由 host 使用已存在的安全原子写流程；失败保留源文件和草稿，不报告成功。外部变化：clean 则后台刷新并重建 source map；dirty 则提示冲突、提供比较/重新加载/显式确认覆盖/另存。不能自动合并或丢草稿。打开时 UTF-8 无效或非支持编码，先只读和提供显式编码选择，不进行自动损坏性转码。
- 自动保存仅指草稿恢复（可清楚配置），不得默认将未提交的格式化/AI 生成内容写回原文件。关闭、切换 Worktree、删除或更换文档等有未保存状态时，沿统一 host 的保存/放弃/取消决策。不能因 Markdown 模块重建而删掉现有草稿保护或工作区恢复。

### 8.3 热更新与恢复

在现有 HandoffEnvelope/WorkspaceUiRestoreState 中增量扩展明确 schema 版本的 MarkdownViewSnapshot（不新建私有长生命周期服务）。通过 host 收集所有窗口的 document/view identity：文件路径与 scope、source revision/digest、未保存文本或受授权的恢复引用、mode、选择/光标 source span、滚动 anchor、目录折叠、split 比例、zoom、code fold/wrap 等。

- 快照无 GPUI Entity、渲染图像、字体缓存、任务句柄及通用 AST 大对象，不复制 GPU 状态。有限大小、版本、完整性校验；大草稿需有经校验的同 scope 恢复方案，超预算时不得沉默截断保存的源文。
- Renderer rebuild 不应影响磁盘文件或工作树。候选 Worker 从快照重建，优先生成前台可见文档，后台补齐其他窗口。Shadow 不持写锁、不弹窗、不抓取网络资源；Active 接管才能执行写操作。热切换收到新世代授权后原子转移锁及未确认编辑输入，按实际状态确认，不通过两条并发保存路径。
- 旧版到新版迁移：已有 DeckDraftSnapshot 字段（window_id/file_path/unsaved_content/cursor_offset/scroll_y）可映射，新字段缺失时用兼容默认值，并明确旧 cursor_offset 计量单位与新 UTF-8 offsets 的转换，不能假定相同。旧滚动像素不能精确映射时回退保存的源码锚点/最接近可见位置；文档文本不能有任何损失。新版回滚至旧版至少可恢复原始草稿、选中路径及光标，新增视图字段可被忽略；不兼容 schema 明确阻止无感切换或安排可恢复的重启。
- 对尚处于中文 IME composition 或未完成编辑事务的窗口，交接前等待可安全捕获的状态或按平台协调取消组合，不假装能跨 Worker 共享 IME 对象。全屏/焦点交给现有 Tier 1，不让 Markdown 发起独立窗口置换。
- 验收：同版本 Worker 重载、新版升级、失败回滚及完整重启；确认草稿内容、光标、文档、模式、滚动和选择连续、未误保存、终端进程继续运行。在无损性没有验证时，禁止以自动提交或删掉回退机制来获得“无感”。

## 9. 安全策略：把 Markdown 当成未受信任的文档

尤其因为 Agent 生成文档、外部仓库和网络文档都可能夹带恶意指令，展示不等于执行。

1. **无执行**：Mermaid click/JS、HTML script、SVG 外部引用、LaTeX shell escape/外部文件读取、运行代码块、自动复制至终端或执行 shell 一律关闭。未来“运行代码”必须另走 Agent/终端授权工作流，不属于 Markdown render capability。
2. **路径与 URL**：默认相对路径以当前 Markdown 文档所在地解析，保留 fragment；仓库根用于授权边界而非模糊搜索同名文件。规范化后确认在授权 root 内，绝对路径、父目录、symlink 跳转出界必须由用户明确许可，不可自动读取。安全读使用同一已验证文件句柄或同等 TOCTOU 防护，避免检查后重定向。未知 scheme、file:// 越界、data URI 超大等阻止并提示；外部 http/https 链接只在用户点击时交给 host。内部链接不隐式执行命令或打开外部应用。
3. **远程图片**：默认占位与点击加载，或用户明确选择的可信范围配置；Web 请求不携带本地会话凭证、cookie、referer、私有路径；仅 HTTP/HTTPS，限制 redirect、超时、传输及解码尺寸，校验 DNS 解析与实际连接地址，防止 private/loopback/link-local/rebinding 路径及重定向绕过。不要为关闭隐私默认而偷偷使用系统浏览器或代理。不可信 SVG 不加载任何外部资源，禁 script、foreignObject、外链字体和嵌套过深实体。
4. **资源授权随视图**：Worktree 切换和窗口关闭时收回 scope/订阅；缓存命中不能绕过此前授权。导出 HTML/PDF/图像默认保留用户明确选择的资源范围、禁止执行内容及嵌入敏感绝对路径，不默认联网或上传。
5. **异常与保全**：坏文件/错误宏/恶意图必须落在局部诊断块，不导致 Worker panic、不影响其他 Agent。结构解析最大深度、字节/节点预算、有限输出像素及有界 scheduler。未知结果不重复执行 Host 保存/编辑命令，IO 操作有唯一 ID 和确认。记录敏感文本最少化。

## 10. 工程交付分期：整体重建，渐进替换

不把现有模块逐个打补丁，也不先删光旧入口造成失去参考基线。新模块在隔离 Worktree 内从零实现，使用旧实现仅作行为测试参照；新旧最后只保留一个生产 Markdown 渲染路径。暂态可并行验证/切换仅限开发测试，不增加长期双引擎维护。

| 里程碑 | 工作内容 | 退出条件 |
|---|---|---|
| M0 架构/引擎验证 | 独立 crate、最小 GPUI demo、字体/数学/图表/代码选型，锁依赖和许可证 | 原生 GPUI demo 显示正文、数学、流程、时序、中英文；离线运行；不存在第二套 GPUI 版本；记录成本、版本、限制 |
| M1 文档内核 | SourceSnapshot、Revision、递归 AST、源码映射、CommonMark/GFM、TOC/anchors、资源授权接口、局部诊断 | 语义 conformance/回归通过；保留原文；无需 GUI 编译 core；已知旧版缺陷由单元测试捕获 |
| M2 阅读布局 | GPUI list、混合 baseline、基础块、普通代码、高亮、表格、图片、查找/选择；RaTeX/Merman 真正显示 | 研发高频语法正确、可见范围虚拟化；公式/图表无伪成功；对长文档、Retina、缩放、多主题测试 |
| M3 编辑和同步 | SourceEditorAdapter、undo/redo、IME、选择、Split 双向映射、后台调度、缓存和滚动锚点 | 变更位置正确；编辑不会在 UI 执行全篇解析；旧任务不覆盖新内容；文档切换/滚动/IME 通过 |
| M4 宿主集成 | ProjectDeck、文件预览、Worktree、原子保存、草稿锁/冲突、主题、快捷键、Worker handoff；资源、权限、异常隔离 | 三个 host 场景共用单一渲染器；新旧升级兼容验收；测试不损失既有工作区与编辑功能 |
| M5 旧模块退役 | 完成入口切换后移除旧 markdown_ast、diagram_math 近似逻辑以及仅用于旧 Markdown 的 deck fields/drawers 等，不删除其他格式通用能力 | 无旧生产调用、无 WebView 兜底、构建测试通过；删除与保留清单、文档、迁移、回滚及完整测量 |
| M6 体验扩展 | P1/P2 能力逐项加入、迭代导出、图表类型、原生矢量、可选 WYSIWYG 等 | 每项扩展通过明确能力表及性能/安全测试，不能降低 P0 质量 |

每批独立 commit，真实路径和测试结果是唯一验收证据。切换前 UI 功能回归未通过就不删除原回退；切换后不要继续维护两套 Markdown 生产渲染机制。仅删除 Markdown 专属实现，保留通用 File/Diff/CSV/HTML/媒体预览、全局 TextInputBuffer、灯箱与热更新通用协议；共享设施若已迁移则先证明所有调用方兼容。不得更改 Git 发布工作流或者自动更新运行中的正式应用。未实现/未验证清晰列出。

## 11. 测试及明确验收门槛

### 11.1 测试分层

- **Core 语义测试**：固定 [CommonMark spec tests](https://spec.commonmark.org/)、[GFM spec](https://github.github.com/gfm/) 与项目黄金 fixtures；利用参考 AST 或预期语义而非在 GUI 运行 HTML 对照。检查 raw bytes、每节点 span 有效、树父子顺序、显示/源映射、重复 headings、多重样式、表格对齐、列表续段、嵌套引用、跨块 footnote 和链接。Unsupported 不允许吞内容。随机截断、Unicode、深递归、危险资源 fuzz/property tests。
- **Math/Diagram 语义与几何测试**：行内公式 ascent/descent、分数、矩阵、aligned、错误命令；公式以字体及 baseline 指标、源文精准复制、Retina 图像 golden 为验收。Mermaid 确认节点、边、标签、样式方向和孤立节点语义正确；加入图片对比但不以“截图看起来像”代替语义测试；没有真正覆盖图族不得声称支持。
- **Layout/Interaction 测试**：多字体/CJK/emoji/RTL，跨块拖选、键盘选取、折叠、极窄窗口、视口 resize、跨显示器、高 DPI、延迟图片加载、带公式段落换行、宽表/宽代码独立滚动、搜索与源文跳转。
- **调度/缓存测试**：文件 A 切 B 后 A 结果迟到；同文档快速输入中只展示正确 revision；改变主题和字号不重解析；引擎升级使 artifact 缓存失效；删除/修改本地图片失效；越界尺寸及缓存压力；关闭文档释放订阅与可回收资源。
- **真实宿主测试**：嵌入工作区、独立文件窗跟随/锁定、单文件预览；同路径多个窗口、同相对路径多个 Worktree、外部改动/删除/移动/只读/权限错误、保存失败原文件不变、冲突草稿不丢；Agent/终端连续输出时仍能交互。切换期间非 Active 无副作用、草稿与滚动恢复，热更新故障注入和回滚。另用真实 macOS GPUI 窗口测时序，不能仅靠 headless。
- **安全与鲁棒测试**：禁止外部路径/SSRF 重定向与 DNS 解析地址绕过、主动内容、复杂宏、巨大或损坏 SVG、恶意文件和病态输入；不自动执行、不静默联网；失败块回退后其余文档可阅读。
- 回归集保留 [02 审查文档](02-markdown-preview-refactor.md) 中的已复现案例，每一项有明确预期；不要用整篇截图掩盖内容丢失。重点覆盖真正的长代码 Chunk 源范围、在 source 第 N 行跳转到准确位置，以及预览文本源范围与原始字节一致。

### 11.2 初始性能 SLO（实际设备上调整）

测试固定硬件/系统、构建 profile、GPUI 版本、文档集、并发 Agent/窗口数、字体、缩放、冷热缓存、输出量；报告中至少列 p50/p95、最长主线程阻塞及峰值内存。以下是建议认领的目标，尚未测量，M0/M2 建立基线后锁定门槛。

| 指标（同一参考 Mac，Release） | 建议初始目标 |
|---|---|
| 首次打开 100 KB 纯文档首个可读画面 | p95 ≤150ms；500 KB ≤500ms；1 MiB ≤1s（复杂图占位，不等待全图） |
| Split 编辑后的正文预览更新 | p95 ≤250ms（含防抖，100 KB 典型文档；重图后台逐块到达） |
| 滚动主线程长任务 | 60Hz 场景帧 CPU p95 <16.7ms；后台重任务不得造成连续多帧停顿；120Hz 目标单独测 |
| 100–200 节点典型 Mermaid 图首次完成 | 目标 ≤1s，慢图可取消/重试，旧画面继续可用 |
| 已缓存公式/图表同条件重绘 | 不重新解析/布局；缩放时尽快复用旧产物，最终按需要清晰重绘 |
| 输入与状态保存 | 不丢字符、不重复写入、不发生跨文档保存；冲突与失败可恢复 |
| 内存 | 10/100 次打开关闭、多个视图与主题切换后趋于稳定；在已设预算下无无界 GPU/cache 增长 |
| 可用性 | offline 与正常连接下基本功能一致；不支持节点的源码与诊断完整 |

以简单 10 KB、100 KB、500 KB、1 MiB Markdown 及复杂混合文档（含百行以上代码、矩阵、不同图族、宽表和多图）分别跑；再跑病态输入、编辑 burst、4 窗、多 Agent 背景输出、实际热更新场景。不能用仅空文本的性能数据替代工程文档。任何预算超限允许安全降级，但必须明确显示原因；首先验证正确性、无损性，再追求延迟。

### 11.3 验收命令与交付物

新 crate 实现后参考以下命令（命令中的新包尚不存在，现在不可运行）：

```bash
cargo check --workspace --locked
cargo test --locked -p snaildock-markdown
cargo test --locked -p snaildock-markdown-gpui
cargo test --locked -p snaildock-ui
cargo build --locked -p snaildock-cored -p snaildock-muxd -p snaildock-ui-worker
cargo test --locked -p snaildock-shell --test seamless_slo_e2e -- --test-threads=1
cargo test --workspace --locked
```

CI 测试与真实窗口测试需区分；基线仓库已有 Vendor GPUI 和三层工作台，测试使用同一提交的辅助程序与隔离 App/data-dir。所有版本、特性、源码、性能结果、截图和局限性明确登记。禁止修改生产运行实例或提交无关的已有工作区改动。

交付验收清单：

- [ ] README/架构文档：支持的语法/图族、限制、原生技术栈、公共 API、依赖及版本、扩展接口、操作指南。
- [ ] Core 与 GPUI 适配器职责单一，两层均有可单独运行的验证；调用关系没有反向依赖业务或新常驻服务。
- [ ] 主界面、三个 host 均使用同一模块；安全策略、全功能草稿/保存/冲突逻辑、热更新验证通过。
- [ ] 测试用例集与基准工具可复现，旧问题复现已被新测试捕获。
- [ ] 有清晰的旧模块删除清单，确认其余非 Markdown 文件预览和全局输入功能不回退。
- [ ] 不支持的扩展准确提示，无假公式、假图、隐藏内容，性能目标与实测偏差如实说明。

## 12. 最终结论与后续演进

对 SnailDock，Markdown 不该继续只是 ProjectDeck 内部渲染的附属函数，而应成为可复用的**原生文档能力**。核心长期稳定的合同是：文档源与 Revision、语义 AST、源码映射、引擎输出、布局坐标、视图交互、HostIntent。将来即使公式引擎更换、Mermaid 扩展协议增加、GPUI 版本升级或者出现新的 AI 文档入口，尽量只修改对应层。

最优先完成的是文本/代码/公式/图表的真实语义与精确交互，再做性能、编辑和宿主切换。保持两套独立可测的库与一个薄宿主适配器，就能兼顾结构清晰、功能完整、易扩展与当前应用的无感热更新目标。**不因为使用原生 GPUI 而降格成近似预览，也不因为追求完整功能而引入 WebView。**
