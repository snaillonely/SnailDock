# SnailDock 原生代码阅读器与统一文档预览架构设计

> 状态：架构设计草案（实施已由 [05-unified-native-document-workbench-implementation.md](./05-unified-native-document-workbench-implementation.md) 统一落地）。日期：2026-12-24。适用平台：macOS / Rust + 项目现有 GPUI 0.2.2。
>
> 本文不沿用旧代码预览实现；仅约束新模块与现有项目的接口。[03 原生 Markdown 设计](03-native-markdown-module-design.md) 的文档语义、公式和 Mermaid 设计继续有效；关于共享源码模型、代码高亮与代码块渲染，以本文为准。两份设计是同一文档工作台的组成部分，不是两个重复的编辑器项目。

## 1. 关键决策与产品定位

SnailDock 的优势是多 Agent、终端、Worktree 和项目上下文。代码阅读器首先应服务于研发人员快速弄清 Agent 改了什么、在什么位置、为什么改，以及核对日志、配置和技术文档。它不是浏览器中的 Monaco，也不必成为完整 IDE。

**建议：一个文档工作台，多个专用视图，一套源码和代码引擎。**

- 所有码源（独立文件、Markdown fenced code、Diff、Agent 输出的代码摘要）共享语言识别、语法分析、高亮 token、代码行布局及主题。不把 Markdown 整体变成代码文件。
- 默认只读、无须安装语言服务器也能完成绝大部分阅读工作；支持显式进入轻量编辑，JSON 一键美化默认生成可检查的预览，不悄悄改磁盘。
- Tree-sitter 是首选结构引擎；语言服务器协议（LSP）可选增强真正的定义、类型、引用等语义导航。二者不是替代关系。不能用文本搜索冒充语义跳转。
- 原生 Rust 管理文档和解析，通过 GPUI 自定义 Element / TextSystem / Native List 绘制所有代码行、侧边栏、弹层和树。Tree-sitter 使用原生 C 运行库、生成的语法及 Rust bindings；不要求每个依赖均以 Rust 编写，但 GUI、适配层和默认业务流程必须是 Rust + GPUI 原生，无 WebView、Electron、Monaco、浏览器、JS 引擎或 Node 作为预览依赖。可选外部语言服务器属于独立工具能力，其实现语言不影响原生预览；若用户不允许 Node 等外部运行时，禁用相应服务器即可。
- 保持现有多进程架构，不为文档预览新增常驻 daemon；不会因解析一个代码文件阻塞终端、muxd、cored 或 Shell。优先做好 UI Worker 内后台任务和统一资源预算。

## 2. 产品规格与优先级

P0 是首次可日常使用的交付线，不是演示版；分阶段上线，但不把未经验证的特性标为支持。P1 是进一步提升日常效率，P2 为可选远期方向。

| 能力 | P0 必须 | 后续 |
|---|---|---|
| 文件打开 | 自动/手工语言识别、普通文本兜底、源文件行号、文件路径/编码/状态、重开定位 | 自定义关联及远程源 |
| 代码阅读 | 准确高亮、多行字符串/注释、缩进线、空白显示开关、等宽字体、自动换行开关、横纵滚动、字体大小 | 当前 scope 高亮、sticky scopes、minimap |
| 折叠 | 函数/类/结构体/模块、控制结构、长注释、数组/对象等语言相关块；全部展开/折叠、折叠层级、自动展开目标 | 折叠策略自定义 |
| 跳转 | 行列、文件内符号列表与大纲、上/下一个定义、括号匹配、前进/后退；在可信且已配置 LSP 的核心语言中跳转真实跨文件定义 | references、implementation、type definition、hover、调用层级、工作区符号 |
| 搜索 | 当前文档普通/大小写敏感/整词/受限正则搜索，高亮、上下一个、统计、折叠内命中可揭示 | 工作区搜索聚合、替换 |
| 操作 | 选择/复制任意跨行文本、复制完整文件/函数、复制带相对路径和行号的引用、跳到选中项、打开所在目录 | 多选区、编辑增强 |
| JSON | 原始/美化/树视图，合法性验证，错误位置、键值高亮、折叠、复制值/路径/整个 JSON，美化可应用草稿 | JSONC 独立方言、JSON Lines、JSON Schema、筛选/JMESPath 等 |
| 文件变动 | clean 自动刷新、dirty 冲突处理、保持定位；同文件多窗共享文档状态 | 按需比较外部变更、三方比较 |
| 轻量编辑 | 显式编辑模式、IME、undo/redo、保存和冲突防护；格式化单事务 | LSP completion/diagnostics、语言 formatter 受控对接 |
| Git 与 Agent | 文件及行位置链接、当前 Worktree 标识、跳转历史、共享代码引擎用于 Diff；不执行代码 | 文件变更标记、行内对比、选择代码发送给 Agent、版本历史 |
| 大文件 | 快速显示源文、按层降级/分段读、明确标识未分析范围，任何预览限制不得截断保存 | 按需磁盘映射/超大数据文档列式预览 |

快捷键由 host 统一注册和本地化：搜索 Cmd+F，转到行 Cmd+L（若有冲突，按全局 keymap 分配），符号导航 Cmd+Shift+O，定义跳转 F12 或 Cmd+点击，历史前进/后退使用 host 已有导航绑定。只在预览获得焦点时生效，终端焦点下同一按键必须保持终端语义。各种状态不能仅靠颜色区分；键盘操作、焦点环、辅助功能文本及系统高对比度必须纳入验证。

### 2.1 界面建议

~~~text
文件树 / 工作区       path/to/file.rs · wt/task-abc · 1,240 行 · Rust
                     [查找] [跳转] [符号] [折叠] [换行] [编辑] [更多]
                     ┌──────────────────────────────────┬───────────┐
                     │  1   ▾ use ...                  │ 本文大纲  │
                     │  2     ...                      │ ▾ impl Foo│
                     │ 21   ▸ fn parse()  … 35 lines   │   parse   │
                     │ 57     fn render() ...          │   render  │
                     └──────────────────────────────────┴───────────┘
                     Ln 57, Col 9 │ UTF-8 │ LF │ 2 spaces │ 语法/语义状态
~~~

JSON 增加 Raw / Pretty / Tree（可选左右并列）。Tree 展开对象、数组和值，点击一个节点在源文/Pretty 中定位，反向选择也可定位节点。长数组先按范围分页，不能渲染数百万 child。Markdown 沿用 Source / Preview / Split，代码块只显示轻量工具栏：语言、复制、折叠、打开独立阅读窗；不在每个小代码块嵌入 IDE 工具条。

## 3. 总体分层与依赖

03 的两个 Markdown crate 保持，但将此前拟放在 Markdown 内部的通用 source、highlight 和 code element 抽出。这是一次设计阶段的边界修正，不要先实现两套代码后再合并。

~~~text
snaildock-ui / document_host
   │ 文件选择、打开位置、Worktree、文件服务、全局导航、权限、热更新
   ├─ snaildock-markdown-gpui ───────→ snaildock-markdown
   │            │                       │
   │            │ 原生 code surface     │ 代码片段输入及 source map
   │            ▼                       ▼
   └─ snaildock-code-gpui ──────────→ snaildock-code
                │                       │
                └──────────┬────────────┘
                           ▼
                   snaildock-document
                 （跨格式的源码与文档合同）
~~~

- **snaildock-document**：唯一共享基础库，无 GPUI。拥有 DocumentId/Scope、Revision、SourceSnapshot、SourceSpan、LineIndex/EditMap、DocumentSession 数据合同、读写能力、搜索/定位合同、任务身份与资源预算接口。可选小型纯数据 ViewState。不是文件服务或第二套持久化。实际文件 I/O、锁、运行权限和持久化由 host 提供；通用 session 状态可由 host 持有，核心仅进行纯状态转换。
- **snaildock-code**：唯一语言服务库，无 GPUI；LanguageRegistry、Tree-sitter backend、syntect fallback、tokens/folds/symbols、JSON CST/formatter、navigation provider、有限缓存与分析请求。其公开模型不是 tree_sitter::Node，不依赖 UI 或 Markdown。LSP 协议适配可置于内部 language/semantic module，启动进程/文件读取/权限由 host broker 控制；首版无需独立 LSP crate。
- **snaildock-code-gpui**：代码原生绘制、虚拟行、DisplayMap、输入/选择、折叠、查找面板、Outline、JSON Tree、History/Navigator、CodeSurface 复用。只依赖 document/code 和项目唯一 GPUI；不依赖 UI、Markdown、runtime。
- **snaildock-markdown**：只管文档语义树、数学、图表、文档索引；依赖 document，代码块引用 CodeSnippet 输入合同（可依赖 code）。不得维护第二份 token engine。
- **snaildock-markdown-gpui**：文档排版和交互；组合 code-gpui 的嵌入式 CodeSurface。Markdown 源码编辑由 host/shared source surface 适配；Markdown 文档本身的数学与图表仍走 03。
- **snaildock-ui**：唯一宿主集成点，新增 document_host.rs（或 document_host/）。根据文件内容/扩展名或用户选择创建 Code/Markdown/JSON/Diff/Plain 等视图；共享 DocumentSessionStore、导航历史、撤销/保存协议、Worktree scope、主题和热更新。保持 ProjectDeckView 为薄路由和容器。统一共享任务池，不给每个文档建线程池，不做模块各自隐式的磁盘读取。

提议路径（按模块归属，不要求一开始全部建空目录）：

~~~text
crates/snaildock-document/src/
    source/{snapshot,line_index,edit_map,encoding}.rs
    session/{identity,revision,transaction,capabilities}.rs
    search/  navigation/  tasks/  diagnostics/
crates/snaildock-code/src/
    language/{registry,detect,pack,capabilities}.rs
    syntax/{engine,tree_sitter_backend,syntect_backend,query}.rs
    model/{token,fold,symbol,analysis}.rs
    semantic/{provider,lsp_protocol,index}.rs
    json/{validate,cst,format,tree,projection}.rs
    cache/  fixtures/（或 crate 根 tests/fixtures）
crates/snaildock-code-gpui/src/
    surface/{view,row,display_map,layout,gutter}.rs
    interactions/{selection,keyboard,find,fold,navigate,editor}.rs
    panels/{outline,json_tree,location_picker}.rs
    theme.rs  embedded.rs  controller.rs
crates/snaildock-ui/src/
    document_host/{router,session_store,file_bridge,lsp_broker,handoff}.rs
~~~

上面新增三个 library crate，加上 03 的两个 Markdown crate。若实际实现发现共享基础薄到只有几个类型，可先以内部 module 落地、稳定再提取；但依赖方向与唯一 source 真源不得改变。不得把所有代码塞进另一个几万行 lib.rs。禁止 GPUI 类型出现在 headless 核心的公开类型中；禁止 markdown-gpui 与 code-gpui 双向依赖；禁止复制 upstream GPUI 成另一个版本。

### 3.1 核心技术选型

| 任务 | 首选 | 选择依据与约束 |
|---|---|---|
| 源码 buffer 与索引 | 项目已有 Ropey；小文件 Arc 字节/文本、小改动 rope snapshots | 保留原始 bytes/BOM/EOL 及半开 UTF-8 范围；行索引和坐标转换由共享库统一 |
| 结构解析 | [Tree-sitter](https://tree-sitter.github.io/tree-sitter/) 原生 runtime + Rust bindings + language grammars | 容错 CST、增量更新、queries 与语法注入，能统一支持高亮、折叠、大纲；不等于编译器 |
| 高亮后备 | [syntect](https://github.com/trishume/syntect)（可用 fancy-regex） | 无成熟 grammar 的语言扩充高亮；缓存跨行 ParseState，不能每行从空状态处理；仅高亮，能力降级可见 |
| 语义导航 | [LSP 3.17](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/)，可考虑 lsp-types 或最小受测协议实现 | 统一能力协商、JSON-RPC、位置编码、定义/引用；不把 LSP 进程生命周期耦合到每个 View |
| JSON | 受限 native tokenizer + CST/严格校验 + token-preserving formatter；Tree-sitter JSON 提供一般高亮和结构 | 不依靠 serde_json::Value round-trip 进行无损美化。serde_json 可做结构化业务数据和普通序列化，不适合要求保留重复键/字面量的路径 |
| 原生绘制 | 现有 vendor/gpui：TextSystem::shape_line、uniform_list/list、StyledText 或 custom Element、canvas/clip | nowrap 等高行首选 uniform_list；wrap 需 display rows/可变高度；真实字体 shaping 避免中文、emoji、Tab 错位 |
| 搜索与 Diff | 本地有界正则引擎、项目已有 similar（差异模型） | 查找跨折叠与跨行；Diff 使用同 CodeSurface 分层叠加，不覆盖真实语法 token |

候选库的文档能力已核对，未编译或实测新模块。实施 M0 锁定一套 runtime/grammar ABI 和 Rust 最低版本，校验 grammar/query 版本、许可证、macOS arm64（如发布 x86_64 则两架构）、二进制大小和离线构建；不直接跟随 latest。构建时使用已生成的、经审查的 native grammar 源码，不在用户启动预览时调用 Tree-sitter CLI、npm 或下载任何 grammar。

## 4. 语言扩展模型：新增语言无需改 UI

### 4.1 首批语言包与支持等级

| 语言 / 文件 | 优先级 | 结构能力 | 可选语义工具（例） |
|---|---|---|---|
| Rust .rs | P0 | 函数/trait/impl/struct/enum/macro/模块 | rust-analyzer |
| Python .py/.pyi | P0 | 缩进块、class/def/async、三引号/装饰器 | Pyright 或 basedpyright |
| C .c/.h、C++ .cpp/.cc/.hpp 等 | P0 | namespace/class/template/function/preprocessor；.h 可手选 | clangd（compile_commands.json 和实际 build flags 影响结果） |
| Go .go | P0 | package/import/type/func/method | gopls |
| JavaScript/TypeScript、JSX/TSX | P0 | import/export、class/function、箭头函数、模板字符串、JSX | TS/JS LSP 适配工具（按可信配置选择） |
| HTML / CSS / SCSS | P0 HTML/CSS；SCSS P1 | DOM/规则块、嵌入 JS/CSS；SCSS 需独立 grammar | HTML/CSS language server |
| JSON | P0 | 严格验证、object/array、键路径、无损美化 | 无须服务器 |
| TOML/YAML、Shell、SQL、Dockerfile、Makefile | P0 高亮与可用 grammar 的结构导航，逐项列能力 | 保证最常见工程配置可直接阅读 | 可选 |
| Java/C#/Swift/Kotlin/Lua/Ruby/PHP 等 | P1 | 按语言包及测试逐个升级 | 可选 |
| Vue/Svelte、混合模板 | P1 | 注入语法、独立结构与映射验证 | 可选 |
| 未知语言/普通日志 | 始终 | Plain Text + 查找 + 行列跳转，明确无结构能力 | 无 |

核心语言 P0 的“支持”指每项分别通过高亮、折叠、文件内符号跳转、错误恢复测试。没有可用结构 grammar 的 P0 配置类语言明确仅高亮，不显示无效折叠菜单。语言服务缺失时不影响基本能力，语义跳转状态显示未配置/启动中/可用/失败；在已配置可信服务器的环境应实际验收 Rust、Python、C++、Go、TS/JS 跨文件定义案例，不得仅测假服务器而宣称全语言语义可用。

### 4.2 Language Registry 与能力合同

语言识别优先级：用户显式选择 > host 文件名精确匹配（Makefile、Dockerfile、Cargo.lock 等）> 后缀/复合后缀 > 有界 shebang/模型线/内容提示 > Plain。歧义扩展保留可手选并按 scope 持久记忆；Cargo.lock 是 TOML，.h 依据可靠配置或提示，.m 等不盲猜。Markdown fence info 首个 language 名称仅用作 alias 识别，不能当命令。对 unknown fence 回退可复制的纯文本。

~~~rust
// 合同示意：不代表可直接编译的确切签名
struct LanguagePack {
    id: LanguageId,
    aliases: Vec<String>,
    extensions: Vec<String>,
    exact_names: Vec<String>,
    backend: BackendId,
    grammar_revision: String,
    queries: QuerySet,     // highlights/folds/outline/locals/injections
    capabilities: LanguageCapabilities,
    semantic_profile: Option<SemanticProfileId>,
}

trait SyntaxBackend: Send + Sync {
    fn analyze(&self, input: AnalysisRequest,
               cancel: &Cancellation) -> Result<AnalysisSnapshot, AnalysisFailure>;
}
trait SemanticProvider: Send + Sync {
    fn navigate(&self, request: NavigationRequest) -> NavigationTask;
}
trait FormatProvider: Send + Sync {
    fn propose(&self, request: FormatRequest,
               cancel: &Cancellation) -> Result<FormatProposal, FormatError>;
}
~~~

分析请求携带 snapshot、上一兼容树的有序 edit list、感兴趣的可见范围、限制、语言包 epoch。返回 immutable AnalysisSnapshot，包含独立的每种能力状态（Complete/Partial/Pending/Unavailable/Error），而非一个“已成功”布尔值。真实语法和 fallback engine 输出相同数据接口。TokenKind 采用稳定语义类（keyword/type/function/constant/variable/string/escape/comment/number/operator/punctuation/tag/attribute 等）；theme 将其映射颜色/font style，token 不携带 GPUI Color。fold/symbol 统一生成带 scope/可靠度/位置的数据。Feature 检测由 registry 决定，UI 不写 if language == "rust" 分支。

添加一种语言的标准步骤：

1. 在编译期语言包中登记 ID、aliases、文件名和 grammar/query；校验版本与 ABI，加载阶段失败只禁用该语言。
2. 以统一 capture 命名映射 token 类；编写 folds、outline 和可选 locals/injections 查询。为 grammar 未提供的查询实现受测试 adapter。
3. 提供真实语言 fixtures（多行注释、字符串、嵌套块、错误或半写完的源文、Unicode）；验证解析、折叠范围与符号位置。添加语法包后 Markdown fences 自动共用。
4. 可选配置语义服务和 formatter provider；增加能力标识、受信任工具声明及专门测试，不修改 GPUI 组件。若语言只高亮，注册 HighlighterOnly。
5. 不允许自动加载项目目录里的动态库、脚本、未受信任的第三方 grammar/query。P2 可研究签名的语言包更新，但运行时插件不是首版前置条件。

### 4.3 语法、注入与增量更新

Tree-sitter 是唯一首选结构来源：对初始 snapshot 建 CST，根据 InputEdit 和一致的 old tree 更新；使用 query 获取 token、折叠节点和声明。并非所有 grammar 自带完整 queries，语言包负责补足，不以 C++ 模板/预处理、Python 缩进、JSX 等语法为同一套括号规则。

高亮输出为按 start 排序的非重叠半开字节 spans，明确 capture precedence（注入语言、嵌套 escape/特殊 token 优先于普通 string 等）。分段查询须保留跨可见范围的祖先和完整注入上下文；不能仅将当前 viewport 文本独立解析，否则上屏的三引号、模板字符串、注释可能变色。HTML 内 script/style 用 injection ranges，Rust 文档注释中 fenced 内容也可逐步注入；限制递归深度和语言数，不运行内容。未知/失败注入保留外层语义和原文。

后台持有 parser/tree 生命周期；UI 读取不可变导出的 token/ranges/symbols。增量路径只在同一 DocId、LanguagePack 版本、基线 Revision、一致编辑映射时成立；删除、批量修改、撤销、外部替换都须正确处理。并发读取树用符合库线程合同的 owned snapshots，不共享可变 parser。query 缓存通过 changed ranges 加上实际文本编辑范围及受影响 ancestors/injections 失效，不只依靠树结构变化（替换同类 identifier 也会改变大纲）。增量结果与从零分析的 fixtures 必须一致。fallback syntect 使用 ParseState/HighlightState 的状态检查点和后续收敛判定，支持持续跨行高亮。

## 5. 文档模型、真实坐标与虚拟化

### 5.1 唯一来源

~~~rust
struct AnalysisSnapshot {
    identity: DocumentId,
    revision: Revision,
    language: LanguageId,
    grammar_epoch: u64,
    tokens: TokenIndex,
    folds: FoldIndex,
    symbols: SymbolIndex,
    diagnostics: Vec<Diagnostic>,
    coverage: AnalysisCoverage,
}
struct FoldRegion {
    key: FoldKey,
    full_span: SourceSpan,
    hidden_span: SourceSpan,
    kind: FoldKind,
}
struct Symbol {
    name: SharedText,
    kind: SymbolKind,
    declaration: SourceSpan,
    selection: SourceSpan,
    container: Option<SymbolId>,
}
struct CodeLocation {
    scope: DocumentScope,
    source: DocumentSource,
    span: SourceSpan,
    revision_hint: Option<Revision>,
}
~~~

SourceSnapshot 保存原始 bytes 信息、逻辑文本、行索引、版本和文件身份；AnalysisSnapshot 只是派生值。对 UTF-8 文本，所有内部源范围使用零基半开 byte offset；用户看到行列一基。Tree-sitter Point.column 为从行首开始的字节数，LSP 位置编码可能 UTF-16/UTF-8/UTF-32（协商结果或默认 UTF-16），GPUI hit-test 则是真实 glyph/cluster 映射。共同的 LineIndex 转换这些坐标；表情、组合字符、宽字、CRLF、Tab、空文档、末尾换行和倒数第二行都需测试。不能用 scalar 的数量替代字节，不能直接将 grapheme index 传给 LSP。

保留原有换行和 BOM，不因阅读或复制视图而重写文件；不支持的编码走只读/用户显式指定转码，不自动替换无效字节后允许保存。任何格式化采用显式事务，记录原始与结果映射。折叠、换行、搜索标记、语义高亮、Diff 底色均只改 projection，不修改源码、不冒出 dirty。

### 5.2 GPUI CodeSurface

显示与分析解耦。每个 ViewId 维护 DisplayMap（source byte/line ↔ display row），根据折叠、wrap、Tab、字体和实际宽度计算屏幕行；source span 始终不变。Source 行可投影到多个屏幕行；折叠区间投影为一个明确的 placeholder，显示隐藏行数和所在语法块。滚动锚点以 source offset + 行内偏移 + 当前 viewport 相对位置为主，不以虚拟 index 或绝对 scroll_y 为真源。

- nowrap：采用 GPUI 等行高虚拟列表或自定义 viewport 范围绘制。只创建可见行及少量 overscan 的 UI 节点。行号 gutter 固定，文本区域横滚，底部提供真实横向范围，不能靠裁掉 overflow 假装支持长行。
- wrap：将视觉行分片、缓存已测高度/行数，采用 GPUI list 或自有 prefix-sum/区间索引；不以固定 line height 强套实际多行。宽度变化以锚点纠正滚动。屏幕行号仅第一行显示真实源行号，其余标 continuation。
- shaping：依据 TextSystem::shape_line 实际签名（单行，不传入换行符）；连续样式合并，避免每个 token/glyph 一个 Element，selection 及 diagnostic overlay 用真实 geometry。Tab expansion 建显示映射；点击到 Tab 区间映回合法边界。长到无法在一帧 shape 的单行先标明局部窗口，分段维护文字顺序、语法和点击映射；仍能复制完整源行。
- 交互：拖拽跨屏自动滚动，Shift+点击/键盘选择，Cmd+A 在阅读器范围选中全部原文；复制依据 source selection，不能只复制可见/折叠后的文字。折叠区内目标搜索命中时展开祖先并定位；折叠本身不吞文本。inline code 只需轻量 text spans。
- gutter：折叠箭头、真实行号、可选 Git markers/诊断，点击跳转/选行；可按主题关掉不常用 marker。高亮、选择、匹配、诊断、Diff 以可组合样式层绘制，不能互相覆盖导致无法阅读。UI 使用 source range 和 hover target 而不是语法节点指针。

### 5.3 折叠与大纲

从 language queries 生成 FoldIndex：fold.full_span 是语法整体，hidden_span 不吞首行/结束括号等必要信息；Python 折叠按 CST suites 而非数空格；JSON 对 object/array；多行注释支持独立区域；嵌套范围规范化为可遍历树，冲突/交叉范围按优先级处理。单行或非法跨度不提供折叠。折叠状态按可持久化 FoldKey（语法种类、邻近上下文、声明标识、原范围与 occurrence）恢复，不使用 Tree-sitter node pointer/当前行号/纯文本 hash 作为持久 ID。通过 edit map 和正确匹配迁移，无法匹配时默认展开而非隐藏不相关代码。

SymbolIndex 同时提供层级 Outline 与可搜索列表。函数、类、trait/impl、method、模块等可折叠展开和精确跳到 identifier；匿名块不伪造名称。按当前 source 位置可标出所在符号。大纲本身虚拟化；查找符号和导航历史可用于同文件和不同文件。局部语法有错时仍显示可信区域，错误/缺失节点导致的不确定 scope 不作为确定定义。

## 6. 代码导航体系：语法导航 + LSP 语义导航

明确区分三个层次：

1. **精确的位置跳转**：文件路径 + 行/列或 UTF-8 span；任何文本均可用。命中即通过 host 打开文件并定位；如果已变化，提供最近有效位置并提示版本差异。
2. **结构与候选跳转**：Tree-sitter CST + Outline 提供声明位置、块边界、括号/作用域内可信的局部候选。可有快速工作区符号索引（P1），结果标注“语法候选”。同名、重载、重导出、宏、条件编译等不能靠文本相同即判定。没有语义证据时展示候选列表或无结果，而非跳到错误定义。
3. **真正的语义定义跳转**：LSP Language Server Protocol。CodeSurface 只发 GoToDefinition，请求在 provider 中被转换成 textDocument/definition 等方法。rust-analyzer/clangd/Pyright/gopls/TS 等工具按各自语言构建、作用域、依赖理解源代码。Tree-sitter 不承担类型检查、跨文件 import/macro/重载解析。

~~~text
用户 F12 / Cmd+点击
 → 确定 DocId、Scope、Revision、源字节位置与导航请求 ID
 → 已配置且已就绪的 LSP？（能力协商通过）
   ├─ 是：同步当前 buffer 的版本，发请求，受限等待
   │      → 0 结果：提示无定义，提供显式候选查询
   │      → 1 结果：校验 URI 与工作区授权，打开、展开折叠、定位
   │      → 多结果：弹出原生位置列表，用户选择
   └─ 否：文件内结构/同名候选（明确非语义）或提示配置
 → 结果返回前检查 identity/revision/worktree/generation/request id
 → 导航成功后记录 from/to history（含 source anchor、view state）
~~~

### 6.1 LSP 工程设计

LSP 不是所有文件打开就运行的通用服务，也不是云端 API。通常本机运行各语言的 server，Rust client 通过 stdio 和 JSON-RPC（Content-Length 按 bytes）、ID、生命周期及能力协商交互。headless protocol 层负责 message 编码解码及 typed requests，host broker 负责进程、目录、信任与工具配置。

- ServerKey = workspace/root canonical identity + WorktreeId + language server/config + toolchain/environment fingerprint；不能仅按语言名或 Git repo 顶层共享不同 Worktree 的分析。相同 scope 内多个视图共享 server 和一个文档 didOpen/didClose 生命周期；最后一个视图释放后空闲退出。按需启动，进程数量初始上限 2–4，可经设置调整。
- 初始化 initialize/initialized，检查 server capabilities，按协议执行 didOpen/didChange/didClose（Full 或 Incremental）及适用的 didSave；文档 protocol version 与应用 Revision 在 broker 中唯一映射。增量同步按双方 position encoding 和前一版本转换；落后/重启时完整 resync。不维护与文档 session 不一致的独立 buffer。
- 入站 stdout frame 有长度上限，stderr 限流；后台异步读写，不阻塞 UI。request ID 唯一、超时、取消、冷启动状态、crash/backoff、关闭及回收；切换文档/Worktree 取消旧请求，不让迟到结果改变新窗口。无能力/未安装/索引中/超时，分别显示原因，保留普通浏览。
- 导航结果的 URI、targetRange/targetSelectionRange 按实际目标文件所用编码及版本转换；支持合法 file://。对 workspace 内结果走 host 的授权文件服务，外部依赖/SDK 路径只在用户允许的读取范围里以显式只读打开；未知 scheme、越权路径拒绝，不能根据工作区名字随便读其它 Worktree。版本未知时重读目标并验证范围；不能保证结果仍准确时明确提示、重新查询。
- 禁止自动执行 server 请求的 workspace/applyEdit、workspace/executeCommand、安装建议等，也不执行自动 code action；P0 仅接收必要的导航/只读能力、受限 configuration、安全记录及诊断。将服务 stdout/stderr 视为不可信输入。配置工具使用绝对 executable + argv，不通过 shell 拼接，用户在受信任项目中显式开启。语言服务器可能加载项目构建脚本、宏、配置或访问网络，不宣称它一定是只读沙箱；默认未信任 workspace 不启动，用户可单独选择禁止相关功能。
- 语义请求无须互联网，但语言工具可能访问依赖网络；不自动下载/运行未知程序，不传代码至第三方服务。用户仅要求预览时，原生 syntax path 即可完全工作。
- P0 完成 position encoding、定义跳转和配置手动检测；P1 复用同一客户端添加 references、hover、diagnostics、semanticTokens/full 或 delta、workspace symbols。语义 token 覆盖同 Revision 的语法 token，迟到/失效时立刻回退语法高亮。

语言服务器可选实现不应变成五套客户端。不开 LSP 时界面不不断提示安装。P0 用实际已安装的各语言服务器验证导航；如某安装/工具链不满足，记录该语言的验证缺口，不能虚报支持。

## 7. JSON 专项：读得清楚、改得安全

JSON 不只是普通高亮文本，也是一种研发人员经常检查的结构化数据。建议原生 JSON 插件复用语言表和 CodeSurface，但提供独立结构投影。

### 7.1 数据语义

严格 JSON 按 [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259.html) 定义语法。必须区分 JSON、JSONC（注释/尾逗号规则由方言决定）、JSON Lines（逐条记录）。首版 strict JSON 支持完整合法 JSON 顶层 object、array 及标量；对 BOM 做显式编码策略，保存保留。禁用 eval、JS、执行脚本、隐式转换 NaN/Infinity 或自动修复。对非法逗号/字符串/尾部垃圾等报告精确位置，cst 容错阅读可继续但不能用容错结果当合法格式化输入。

结构模型应保留有序 object member 列表而非 Map：每个成员保留 raw key、可解码的 key、key/value span、duplicate occurrence、number/string 原始 lexeme、数组索引。重复键不吞掉，不变成最后一个值，给出警告（RFC 对重复名称存在互操作性问题）。未配对 Unicode escape 等特殊字面量记录错误或互操作警告并保持原文；不得以替代字符重写。

~~~rust
struct JsonNode {
    id: JsonNodeId,
    span: SourceSpan,
    kind: JsonKind,
}
enum JsonKind {
    Object(Vec<JsonMember>),
    Array(Vec<JsonNode>),
    Scalar { kind: ScalarKind, raw: SourceSpan },
}
struct JsonMember {
    key_lexeme: SourceSpan,
    key_decoded: Option<String>,
    occurrence: u32,
    value: JsonNode,
}
~~~

实现可采用 arena + index/iterative 栈避免深度递归溢出。节点延迟展开放大数组，Tree 的每行带类型、简洁值、子项数量。JSON Pointer（RFC 6901）使用正确的 / 和 ~ escaping，重复键在 UI 显示 occurrence，标准 Pointer 无法唯一定位时明确歧义并可复制内部节点定位信息，不发明与标准混淆的路径。数字树视图始终显示原始 lexeme；不经 f64。选中字符串可分别复制 JSON 原始值与解码文本，按钮语义清楚。

### 7.2 一键美化不是反序列化再序列化

用户点击美化后默认进入 Pretty 只读视图。formatter 通过严格 tokenizer/CST 验证原文，**仅改变字符串/数值/关键字 token 之外的空白**，不排序键、不删重复键、不改数字写法（1e+09、-0、超大整数）、不改字符串 escape 或斜线、不把 Unicode escape 强制变为字面字符。默认 2 空格缩进，可选 4/Tab（strict JSON whitespace）；继承换行风格及终止换行策略。空对象/数组规则明确，语义与词素顺序保持。

合法性校验与格式化共享一套严格 token/parser 规则，检查 EOF/结构状态与深度/大小预算。不能仅凭 tolerant grammar 无 ERROR 就判定严格 JSON；实现前检验现成带 token spans 的 native parser，若不满足保真合同则写一个小型迭代 lexer/grammar validator，复用确定的 JSON 标准而非用正则拼格式。独立 serde_json 验证用于普通输入差异测试；对数字范围/重复键/特殊 escape 不以其 Value round-trip 为权威。

~~~text
SourceSnapshot(rev N)
 → Strict validation + token ranges + immutable tree
 → whitespace-only layout（后台）
 → FormatProposal { base_revision, formatted_text, edit_map, warnings }
 → Pretty preview
    ├─ 复制美化结果：不改变原文
    ├─ 应用至编辑草稿：验 base_revision + scope + writer token，
    │   作为一次 undo/redo transaction，变 dirty，不写磁盘
    ├─ 另存：host 选择位置并授权，安全写入
    └─ 取消：原 bytes、dirty、undo 不变
~~~

source 与 Pretty 之间由 token correspondence + whitespace edit map 映射。点击 Pretty 行的节点向 Raw 定位时不能把格式化行号直接当源行。File changed / 文档已编辑 / Worktree 改变 / Shadow Worker 使 proposal 失效，要求重算。已格式化且完全相同则 no-op，不产生 dirty 或保存操作。非 UTF-8 或超限输入进入明确的只读降级模式。无效 JSON 显示位置与错误说明，不允许“美化”按猜测修复（未来独立修复功能必须给 diff 和确认）。

验收例（原始非空白 token 必须逐个完全相同）：

~~~json
{"id":9007199254740993123456789,"z":1e+09,"neg":-0,"name":"\u4e2d\u6587","a":1,"a":2,"v":[true,null,"x y"]}
~~~

美化前后编号、两个 a、指数、负零、escape 字面量和 key 顺序均保持。另测空数组、顶层 number/string、深嵌套、大数组、CRLF、含制表符、尾逗号、注释、非法 UTF-8、引号内 \\ 与空格、重复键、末尾垃圾。变形测试：随机合法 token 序列 → 美化 → 词素一致；格式化幂等；源与 Pretty 节点互定位；输入失败或超预算原 bytes 不变。

## 8. 与 Markdown、Diff 及其它文档格式共同设计

03 保留 Markdown AST 和独立虚拟块布局。但是 code block 从 Markdown 语法中提取**逻辑内容**与源文映射：围栏、quote/list indentation、被去掉的前缀/转义和换行必须建立 piecewise SnippetSourceMap；不能简单用 block.start + local_offset，尤其是嵌套列表/引用。CodeSnippet 标识由 DocumentId + stable Markdown NodeId + Revision + language + content digest 组成，重复内容块仍是不同位置。

- Markdown 生成 CodeSnippet（文本、language hint、line offset / source span map、read-only capability）；code core 分析；code-gpui 提供 Standalone / Embedded 两个 presentation mode。Embedded 不启动 LSP、不将 snippet 注册为真实项目文件、不自动写入、不产生真实 Definition 假目标。点击“打开独立阅读”使用同样的 snippet id/source map，允许复制或跳回 Markdown 源码。
- Markdown 大量小块只按可见范围优先分析，内联代码不建 parser 每行；长代码块通过 parent virtual list 分解为 code rows/chunks，避免一个 nested list 申请无限高度和双重垂直滚动。用户选择跨普通段落与代码块时，Markdown selection controller 调用 code surface 几何及 range 映射，由父文档负责统一滚动/选区/复制；代码块内横向滚动独立。
- 带 json fence 时可显示“美化预览”，只返回只读格式化片段；除非宿主提供明确的 Markdown 源文编辑事务，不允许把美化文本直接写回围栏。数学/Mermaid 等语义 fenced blocks 仍由 Markdown 专用模块处理，源码查看可复用 CodeSurface。
- DiffView（建议 P1）左右或统一视图共用原生行布局、token、查找、复制和位置跳转；DiffSource 有 before/after revision/side，语法必须分别在完整 before/after 上分析，不能把 hunk 行独立解析；Git 基础版本、工作区草稿含义由 host 提供。Deleted/Added 稳定 span 和真实行号分别映射；跳转目标默认明确选择当前版本，不误打开改动前的行数。
- 统一 FilePreviewRegistry 后续可扩展 PDF（原生 PDFKit 适配或 Rust 渲染）、图片、CSV/TSV 表格、日志、Notebook 数据（静态，不执行 cell）、二进制 hex、独立 SVG/图表。各专用视图仅依赖必要的 source/capabilities，不将所有格式塞进 Markdown AST 或 CodeSurface，不让可预览文件类型自动获得执行权。

**避免过度共享**：通用 document 是 identity、source、revision、search/navigation/session 合同，不是万能文档 AST。JSON CST、编程语言 CST、Markdown AST 独立；各自专有的树、虚拟布局和派生 artifact 不合并。共享可复用能力，而不是抽象每个 renderer 的所有内部细节。

## 9. 性能、任务和缓存

最重要的测量目标是 **time-to-first-readable**（原文可滚动可选择）与 **time-to-analysis-ready**（高亮/折叠符号已就绪）分开，不能为等待全世界索引卡住打开文件。

~~~text
Open(scope, file)（host 后台 I/O）
  → 快速 SourceSnapshot / LineIndex → UI 首屏 plain
  → Language detect → 可见区优先 → token / outline / folds
  → 补齐可见区外分析 → 可选空闲语义服务
  → 结果仅在同一 doc/revision/language/query epoch/generation 合并
Edit / external reload → new revision → cancel/coalesce → incremental or full parse
~~~

- 文本文件检测先读有界 header，小文本可快速完成；不在 render()/selector 回调中同步读文件、跑 parser/query、格式化、Git、LSP 通信或启动外部进程。编辑防抖约 40–100ms，首次打开和导航需求立即优先。所有异步 job 带 DocumentId、Revision、语言和分析配置 epoch、JobId、Worker Generation。UI 线程只提交结果及构建当前 viewport geometry；旧结果不得覆盖新文档，高亮 Pending 时安全 plain。
- 后台任务池与 Markdown 03 的公式、图表共享总资源预算（初始 2–4 CPU workers，根据机器调节，结构分析通常 1–2 并发，重图/重 JSON 限流），前台窗口 priority > 可见 Markdown snippet > 后台分析。取消必须贯穿 I/O、parser（采用锁定版本支持的 progress callback 等）、query、format 和搜索；有些原生外部语法 scanner 可能不合作，不可假称取消可立即硬终止，采用超时/限并发并在验证失败时禁用有问题 grammar；将来必要时把重任务放到按需 helper，而非先新建 daemon。
- 缓存分层：source+line index（按 session 引用，dirty 不驱逐）→ CST/语法产物（DocId/rev/language/grammar/query version）→ theme mapping（主题 epoch；主题切换不 reparse）→ line layout（source span/font/features/width/tab/wrap/scale/style generation）。每层按字节 budget 和 LRU，CPU 产物可跨 view 复用；GPUI glyph/layout 与纹理由适当线程、窗口/scale 管理。不得按纯 hash 或路径推定文档身份；共享缓存只共享内容安全的部分，Worktree/LSP 结果绝不跨 scope。
- viewport scroll 只 shape 可见行及 overscan（初始 1 个 viewport），不因后台完成一个文件就全工作台 notify。滚动、折叠、主题切换、window resize、JSON 树展开保持源锚点，避免跳顶部。仅有相关文档变化时 re-render。
- 大文件采用分档；建议初始阈值：≤2 MiB 且 ≤100k 行完整分析；2–10 MiB 或更长文件先 plain，按语言与预算决定是否全树/高亮；>10 MiB 默认只读分页/段读，异步行索引，用户可请求有限范围分析；超大文件不盲目加载全部或向 LSP didOpen 巨大内容。不能只解析片段就声称全文件语法准确（跨行 state），区间高亮无上下文时明确 plain/partial。巨大 JSON Tree 在 strict 全文验证或索引可完成时才提供，超限便明确禁用。
- 预算示例（M0 实测后调整而非承诺）：源码支持读写及恢复上限与阅读分析上限独立；单次 JSON 美化初始 5 MiB/嵌套深度 256/输出上限 32 MiB，重复键与节点数按预算；单行 16 KiB 以上进入分段 layout，单文件解析查询设时限及 max captures，CPU 语法/布局 cache 与 Markdown 共享总体上限初始 128–256 MiB；dirty 草稿和原始文件 bytes 不作为可丢弃的 cache。达到预算明确展示降级原因；绝不自动用部分文档覆盖原文件。对超长一行的 minified JSON 先验证/美化后台再显示 Pretty 多行，可独立取消。

上述阈值可经 fixture 与真实项目测量调整，要记录实际内存规模（含树/CST、buffer、snapshot 历史和 GPUI 缓存），不是只看缓存计数。

## 10. 与 SnailDock 其它模块集成及安全

现有工程在 Cargo workspace 使用 vendor/gpui 0.2.2、Ropey、serde_json 等。ProjectDeckView 加入 EmbeddedWorkspace / PersistentFilesWindow / StandaloneFilePreview 三类 host 场景，current_deck_root() 提供当前实际目标根。surface_protocol.rs 中 HandoffEnvelope 具有可版本化 sections，DeckDraftSnapshot 包含 window_id/file_path/unsaved_content/cursor_offset/scroll_y。这些只是新模块对接面，不复用旧代码预览的内部实现。

| 模块 | 对接设计 |
|---|---|
| ProjectDeck / File Window | file router 根据显式文件类型创建 view；持有 DocumentSessionStore，路由 OpenDocument/RevealLocation/CloseDocument；不要由 code core 直接操作窗口 |
| Workspace / Worktree | host 发出明确 project/root/worktree/source identity；独立 session 之间即使相同相对路径也不共享语义和写锁；Worktree 切换保留各自阅读历史 |
| Terminal / Agent | 复用 host 文件链接打开协议，支持 path:line:col（含空格、相对路径、带 scope 的结构化引用）；终端来自会话的根而非当前全局根，非授权外部路径必须校验；新增“复制带位置引用”，未来送 Agent 仅显式用户操作 |
| cored / runtime / storage | 继续拥有工作区、设置、身份、数据与写授权业务；文档模块不自行管理 SQLite/Worktree 命令、不新建数据库。若需持久 view state 增加可迁移字段或 host 批准的 bounded 数据 |
| Git | 读取状态、diff、revision 由 host 后台服务提供，取消与身份检查；不让预览触发 checkout/rebase/commit/merge |
| 系统主题 / 设置 | 共享 CodeTheme/FontSettings、语言别名与显示选项，统一全局设置真源；文档级 wrap/fold 与全局默认区分；修改配置通过 host |
| 文件读取 / 写入 | 始终通过统一 file bridge 规范路径、核对权限、读取原始 bytes；写入采用单写者 revision transaction、文件基线校验和既有安全原子保存；错误不丢草稿 |
| Tier 1 Shell / Tier 2 UI Worker | Shell 继续拥有窗口/焦点/输入转接/热更新编排；Worker 持有 GPUI entities、文档视图与缓存，交接仅数据快照；muxd 和 cored 不参与代码 paint |

### 10.1 文件会话和数据安全

- 同一物理文档多窗口以 host 规范的文件身份和授权 scope 建立 session，编辑锁还须识别 symlink/hardlink 等别名（避免跨 scope 同 inode 被两次独立修改）。不同 Worktree 即使相对路径同名亦保持独立 view/navigation identity。外部文件、Git blob、内存 snippet、stream 作为独立 DocumentSource，默认只读。
- 每次保存基于显式 source revision 和磁盘版本（mtime/size + digest；必要时 identity）。在写回前校验权限/文件身份是否变化，锁定本次 write operation；应用已有同目录 temp + 完整写入 + atomic replace 流程，必要时 保留文件权限元数据；失败不清 dirty。注意外部进程无法凭应用锁完全排除竞态，应尽量用文件句柄/同目录约束和临近校验降低 TOCTOU，不能承诺无条件 CAS。若有更新 revision，保存成功只更新被保存版本，后续稿仍 dirty。
- clean 外部变化：后台刷新，依 edit map 或行内容上下文恢复锚点、fold/selection。dirty 外部变化：标明冲突，提供比较/重载（确认弃稿）/另存/明确覆盖，不静默 reformat 或覆盖。Close/切换/重名/删除沿统一保存/放弃/取消行为。
- Markdown、代码、JSON、配置、Diff 一律当不受信任数据。不执行源文、HTML script、JSON value、Markdown code fence 等；粘贴或查找同样安全。仅用户明确授权的可信外部工具才运行（例如 LSP）。拒绝越权路径/URI、../../、symlink escape；读取外部依赖时使用 host 单独授权并保持只读。控制字符/方向控制影响代码可读性时提示，可显示不可见字符而不改源文。
- clipboard/export/Agent 附件必须由用户发起，默认不上传；用户查看 .env、API payload 等敏感代码时不把文本、格式化内容、请求等写入诊断日志或遥测。资源限制和错误可记录长度、耗时、类型，避免完整内容。

### 10.2 热更新、窗口切换及故障恢复

复用 03 的总体原则：在 HandoffEnvelope 增加共享 DocumentSessionSnapshot 与按 view 的版本化 CodeViewSnapshot/MarkdownViewSnapshot（或同一 section 的 discriminated variants）；注册独立 schema/tag 并兼容旧 DeckDraftSnapshot。示意字段：

~~~text
DocumentSessionSnapshot:
  source id + scope + canonical identity + revision/saved revision + digest
  source encoding/newline + dirty + 原草稿或授权恢复引用
  写入状态/冲突状态（须确保已确认写操作不会重放）
ViewSnapshot:
  view id + document id + kind/mode + language override
  source selection/cursor + scroll source anchor + relative offset
  wrap/tab/font zoom + fold anchors + Outline/JSON Tree 展开路径
  find text/options + 导航历史（大小受限）+ Pretty mode（可重算）
~~~

绝不序列化 parser、树指针、task handles、GPU texture、GPUI Entity、语言服务器 PID/stream 或大型派生数据。所有视图快照可重建；草稿是不可丢失数据，预算不足使用受授权可恢复引用并验证 digest/完整性，无法保证则拒绝无感切换，不截断。

Shadow Worker 只能读、预热可见文档与 syntax，禁止写、发外部授权弹窗或抢占唯一编辑锁。LSP 默认为 Active Worker 下的 host broker 管理，Shadow 不复用旧 stream 或在同 scope 启动第二个具有副作用的 server。候选 Worker 先 plain/结构恢复，接管后按需重新初始化 LSP、完整同步当前草稿；不能保证可立即接管语义索引，因此显示短暂“语义分析恢复中”但基本阅读和输入正常。旧 Worker 退休后有界关闭其 owned 进程；失败回滚保持旧端状态或明确重建，不误杀用户自己的工具进程。

切换前处理 IME 未完成组合、在途保存、编辑事务和输入去重，锁转移及新旧代写 fence 沿现有协议。保存成功不能靠新旧两边猜测，使用 operation ID/真实完成确认；兼容旧版的 cursor_offset 单位不可直接假定是 UTF-8。新格式化提案属于派生状态可丢弃后重算，但已经应用的草稿内容必须无损。故障回滚/完整退出恢复草稿、路径、选择、fold、JSON mode 和相对滚动位置，终端/Agent 不受影响。

## 11. 交付计划与并行边界

不需要先把所有旧代码删掉。设计可以完全摆脱旧结构，实现时应先构建新闭环再一次性退役旧生产路径。不要让两套预览都可写同一文件或长期保留隐藏分支。

| 阶段 | 可交付成果 | 完成门槛 |
|---|---|---|
| M0 原生技术验证 | core 小型独立 demo（offline corpus + 现有 GPUI 的代码 viewport）；Tree-sitter ABI/query、核心语言、JSON 严格保真、UTF-8/UTF-16 映射、真实 LSP 至少 Rust/Python 先验、Microsoft/Apple 字体 shaping | 不用 WebView；原始源码完整；100k 行滚动和多语言跨行样式验收；记录性能和许可证 |
| M1 共享文档基座 | 新 document 类型、source index、HostSession 写入合同和生命周期，LanguageRegistry、token/fold/symbol 接口 | 单一 DocumentSession、scope/revision、坐标及可取消任务正确；03 同步复用接口 |
| M2 代码原生阅读器 | GPUI CodeSurface、折叠/查找/行跳转/大纲/复制/主题、核心语言包 | P0 语法能力矩阵、真实多语言 fixtures，plain fallback 与折叠命中测试 |
| M3 JSON | Raw/Pretty/Tree，校验/警告/映射/原样 token-preserving formatter，应用草稿事务 | 保真测试、重复键、大整数、invalid JSON 不修改、撤销恢复、虚拟树 |
| M4 Host + Markdown | ProjectDeck 三宿主路由、Markdown code block 共用、文件状态/热更新/多窗/Worktree/Agent path links | 只一个源码、写锁与 host 保存路径；end-to-end 实际窗口和热更新恢复 |
| M5 语义导航 | LSP broker、核心语言 profile、可信启动、能力协商、跨文件定义、导航历史 | mock 乱序/失败测试 + 各实际配置服务器跨文件案例；无服务器不阻塞 |
| M6 退役旧路径 | 用户切换新模块，清理旧 preview renderer 及重复缓存/高亮/行导航；迁移必要 view state，依赖检查 | 现有关键场景回归通过，生产只保留新渲染路径，03 新 Markdown 与 code 无两套引擎 |
| M7 扩展 | Diff P1、诊断/引用/type hover、JSONC/JSONL、更多语言、其它预览 formats | 每项独立 feature 和验收，不拖慢基本路径 |

适合 Worktree 并行推进：先固定 M1 最小共享 API 和 fixtures；A 负责 document/host，B 负责 code core/语言包/JSON，C 负责 CodeSurface/GPUI，D 负责 Markdown 接口及 LSP protocol（若人数更少可顺序做）。共享接口变更必须先协调，不应不同 Worktree 同时重写同一 HostSession 或 Cargo workspace lock。集成 Agent 合并后校验 exact SHA、统一 Cargo.lock/ABI features，再跑完整测试。不要为了完成文档自行触发合版、发版或热更新。

## 12. 可执行验收清单

### 12.1 功能和数据正确性

| 测试组 | 必须覆盖 |
|---|---|
| 多语言 | Rust macro/raw string/lifetime/trait/impl，Python 三引号/缩进/装饰器，C++ template/namespace/宏/重载，Go method/struct/raw literal，JS/TS 模板字符串/JSX，HTML script/style injection，配置类 language aliases |
| CST 和折叠 | 嵌套、错误恢复、重叠/重复块、全部展开/折叠、同名函数、修改首行引发下方 state 变化、从隐藏命中到可见源位置 |
| UTF 与坐标 | emoji + combining mark + 中文 + Tab + CRLF，跨行选区/复制、LSP UTF-16 与 UTF-8 转换、目标行超出、window scale/font 改变 |
| JSON | 7.2 的 fixtures；严格验证 raw tokens 一致、Pretty ↔ Raw、树路径与重复键、格式化幂等/undo、失败不保存 |
| LanguageRegistry | .h 歧义、Dockerfile、Cargo.lock、TypeScript/TSX aliases、未知 fence、grammar ABI/query 加载失败、手动切换语言 |
| LSP | position encoding、full/incremental sync、多 view didOpen/Close、防错 scope、乱序/超时/重复/取消、协议畸形、外部路径权限、server 重启、多个候选、不支持能力、实际跨文件符号 |
| Markdown | 普通/嵌套 quote/list fences，截取内容映射、JSON 美化仅预览、两处相同代码块、长代码块跨 segments 不丢行，跨段选择/查找；数学/Mermaid 不受影响 |
| 文件 | 外部修改，脏稿多窗，授权和 symlink/hardlink，保存错误，格式化 proposal stale，main 与 Worktree 同路径，权限不可写，二进制/编码异常 |
| 热更新 | 同版本 Worker reload、版本升级/回滚、Active/Shadow 写权、草稿/光标/折叠/查找/滚动恢复、IME/保存进行中、终端不中断 |
| 故障与压力 | Parser/grammar/query error，大文件/单行 JSON，重度 regexp，缓存驱逐/内存增长，连续打开关闭/快速切换，上千符号/深层树，恶意消息及 URI，旧 job 结果迟到 |

属性测试：offset round-trip（仅合法边界）、CST 增量分析与 full parse 的折叠/符号/highlight 一致；DisplayMap 逻辑行与可见行往返、隐藏行自动 reveal、拷贝原 bytes；格式化词素序列及幂等；多 ViewId shared session 和读写唯一性；随机取消/切换/热交接顺序下没有 stale apply/dirty loss。

### 12.2 初始性能目标（不是已测结果）

在用户目标 Mac（例如当前 Apple Silicon，记录具体机型/内存/刷新率）、Release 构建、固定字体/窗口/内容与冷/热缓存两组测量；统计 p50/p95/p99 和 peak RSS，不以单次开发机感觉代替数据。建议起始 SLO：

| 场景 | 起始目标 |
|---|---|
| 100 KiB 常见源码 cold 打开首屏可读 | p95 ≤ 150 ms；高亮/折叠 ready ≤ 350 ms |
| 1 MiB 源码首屏 | p95 ≤ 500 ms；分析不得阻塞用户操作；复杂 grammar 单列分析时间 |
| 100k 行文本/代码快速滚动（nowrap/wrap） | 60 Hz 环境 CPU frame p95 ≤ 16.7 ms；记录 GPU/刷新帧、掉帧和内存；可见 UI 节点随 viewport 而非文件行数增长 |
| 编辑/查找/折叠 | 交互下一个反馈 ≤100 ms；局部高亮普通 100 KiB 工程 p95 ≤250 ms；定位大纲时不阻塞全文件解析 |
| 1 MiB 合法 JSON 美化 | Pretty 首屏 p95 ≤ 1 s，过程可取消，原文件写入次数 = 0 |
| LSP 已就绪定义跳转 | 请求到结果目标 p95 ≤500 ms（标记语言/项目规模，冷启动/索引另列）；等待可取消，超时保持阅读 |
| 连续 100 次打开/关闭、多个终端和 Markdown 同时输出 | 文档缓存有界，无持续泄漏；终端事件/输入延迟不因分析异常大幅增加；用无工作负载基线比较 |
| 热更新 | draft bytes、已确认输入不丢失/不重复；旧/new 代并发保存次数 = 0；先恢复源文再补语义 |

超时或超预算是功能状态而不是隐藏故障；显示 partial（含范围）并能读原文。不应以降低准确性、截断文档、吞掉代码/错误或禁用终端功能来达到性能指标。实际测量若无法达到，记录瓶颈和调整依据。

### 12.3 交付检查和参考

每阶段先跑相关 headless crate tests、GPUI 行映射/选择/导航场景测试和 macOS 实际窗口（Light/Dark、不同字体、IME、全屏、三 host、Worktree、热更新），再按项目规范统一 cargo fmt/check/test --workspace、锁定 deps/license 和使用说明。不得只以 Rust 测试通过宣称真实 UI 已验证；语义集成测试依赖哪些可选工具逐个记录。在新路径没有覆盖原有保存、恢复、文件链接之前不删除旧生产路径。

上游技术参考（用于 M0 选型，非已经安装或验证所有语言）：
- Tree-sitter [基础解析与坐标](https://tree-sitter.github.io/tree-sitter/using-parsers/2-basic-parsing.html)、[高亮及注入](https://tree-sitter.github.io/tree-sitter/3-syntax-highlighting.html)、[tags 导航](https://tree-sitter.github.io/tree-sitter/4-code-navigation.html)、[Rust Parser API](https://docs.rs/tree-sitter/latest/tree_sitter/struct.Parser.html)。
- Syntect [ParseState](https://docs.rs/syntect/latest/syntect/parsing/struct.ParseState.html) 用于跨行状态和检查点后备方案。
- Microsoft [LSP 3.17 规范](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/)，实际工具按各自官方安装和项目配置管理。
- IETF [JSON RFC 8259](https://www.rfc-editor.org/rfc/rfc8259.html)、[JSON Pointer RFC 6901](https://www.rfc-editor.org/rfc/rfc6901.html)；[serde_json](https://docs.rs/serde_json/latest/serde_json/) Value 结构是普通 JSON 数据模型，不是本设计的无损格式化 AST。
- 当前项目 vendor/gpui/src/elements/{uniform_list,list}.rs、vendor/gpui/src/text_system.rs 提供首期原生组件与 shaping 接口。03/02 文档分别作为 Markdown 目标规范与回归输入。

## 13. 对文档工作台的进一步建议

按研发日常使用价值排序，而不是继续堆功能：

1. **Agent 与文件定位闭环**：终端/Agent 生成的文件:行号直接打开所属 Worktree，预览后复制精确范围回 Agent；检测文件更新并保留当前阅读位置。这是 SnailDock 相比单独 Markdown viewer 或编辑器最有价值的连接。
2. **变更阅读**：在文件树显示 Git 状态、代码 gutter 显示行级新增/删除/修改，点击在原生 Diff 展开上下文，支持查看当前 Worktree 相对于目标提交的变化。不要把“代码已打开”误当“改动已审阅”。
3. **统一文档导航**：统一的打开文件/跳转/查找/历史路径，不因 Markdown、JSON、代码、Diff 类型不同而失去选择、快捷键和位置。跨窗口可以独立 pin；工作区自动跟随与手动锁定模式明确。
4. **结构化数据优先扩展**：CSV/TSV 的虚拟网格和类型/列宽、日志按行过滤跟随与冻结、PDF 原生预览、图片高分辨率缩放；Notebook 先静态查看。所有都遵循 document host、read-only、异步任务与权限。不要因 HTML 文件而引入 WebView 技术栈到整个预览模块；HTML 源码由 code surface 展示。
5. **谨慎扩展编辑器**：先确保选择、复制、查找、折叠、跳转、JSON、改动对比和稳定保存；IDE 级重构、debugger、build、终端命令生成、包管理等继续交给现有 Agent/终端或用户 IDE。可通过打开外部编辑器的显式 host action 协作，而不是无边界重造。

最终应形成：以 SnailDock 为研发工作台，Markdown 负责技术语义和图文呈现，Code Reader 负责真实源代码与数据阅读，Git/Diff 负责审阅，Agent/终端负责执行；它们共享同一文件身份、文档数据和导航体系。基础路径不依赖 LSP，而可信语言服务把“看代码”升级为“顺着真实定义读整个项目”。只有在正确性、性能和无损交接经过实测后，才删除旧预览实现。
