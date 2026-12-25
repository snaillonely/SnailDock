# SnailDock 原生文档工作台重构实施规范（Markdown + Code + JSON）

> 状态：**P0 实施主体已落地并完成自动化验证（2026-12-25）**；剩余 3 个可选外部 LSP 工具实测（Python/Go/TS）与人工实机桌面目视/帧率验收如实标注 `BLOCKED` / `待人工验收`。项目：SnailDock，macOS / Rust + GPUI。当前 19 成员 Workspace 已落地 5 个原生文档工作台 crate（`snaildock-document`、`snaildock-code`、`snaildock-code-gpui`、`snaildock-markdown`、`snaildock-markdown-gpui`）及 `crates/snaildock-ui/src/document_host/` 统一宿主层。
>
> **交付给实施 Agent：只需阅读本文并检查当前代码，即可独立完成 Markdown、代码和 JSON 预览重构。** 本文完整规定功能边界、架构、接口、选型、实施顺序、迁移、测试及退役条件。之前的分立设计不再是执行依据，不需要回查；项目现有工程纪律、发布与热更新协议仍须遵守。
>
> 注意：本轮实测命令、锁定依赖版本、Release 基准数据及未覆盖缺口已如实登记于第 11.4、12.4 与 12.5 节（详见 [06-native-document-workbench-review.md](./06-native-document-workbench-review.md) 第 7.1 节追踪矩阵）；未安装工具与未执行项均不虚报通过。

## 0. 给实施 Agent 的任务指令

**任务：在隔离 Worktree 中完成一个可运行、可测试、可迁移的原生文档工作台，替换旧 Markdown 和代码预览。** 不延续旧解析和拼装式显示，但保留真实可用的共享文件、输入、草稿、保存、权限、窗口及热更新能力。第 11 节是实际工程任务顺序；第 12 节是完成定义。完成每一阶段后继续下一阶段直至 P0 全闭环，不以仅制定计划、建立空 crate、单一演示页或实现其中一个模块作为完成。

- 先确认 checkout、HEAD、分支、已有未提交修改、workspace 成员、当前项目指令及真实启动入口。使用自己的 Worktree，不复位或覆盖用户 main 的未提交修改。仅按明确授权创建/合并/删除 Worktree、提交或推送；不要自行触发正式发版、升级用户运行中的 App、变更 release workflow 或版本策略。若在主工作区需要暂存交付，汇报变更与测试，不擅自清除他人的修改。
- 冻结需求：P0 为本次重构的交付门槛；P1/P2 是扩展合同和未来工作，不在本次无限扩张开发范围。LSP 是可选运行依赖，但代码中的真实跨文件跳转接口与可信工具工作流、核心语言验证是 P0。预览基础功能完全离线可用。任何不满足 P0 的情况必须标为阻塞/未达标，不可悄悄调整能力矩阵。
- 所有实现选择服从同一架构：一份文档真源、一条保存路径、一个语言注册与代码引擎、一套主机适配层、两类有各自语义的原生视图、共享资源预算。不能让 Markdown 再拥有一套专属高亮/源码编辑器。
- 工程顺序：先锁定依赖与共享接口，再完成独立可测的 headless core、原生阅读与编辑、JSON、数学/图表，随后完成三种宿主及 LSP 和热更新联合验证，最后退役旧生产入口。可以按里程碑独立推进或由多个 Worktree 并行，但必须由一个集成负责人验证最终完整候选。
- 对每个里程碑提供实际变更文件、可复现测试、命令及结果、性能原始统计、支持矩阵和风险清单。发现可逆的编译/接口/兼容问题应自主解决；如果候选引擎不能正确支持必备能力，应更换或补充受测试的原生实现，不能以近似字符或假图代替。无法完成的真实系统测试明确列出缺口。
- 本文中 Rust API、目录和测试名为建议的稳定契约，不是要求机械复制尚不存在的类型。Agent 可调整私有实现、精确函数签名或依赖版本，但必须保留职责边界、数据不变量、用户交互及验收标准。不得为了通过测试削弱保护、跳过关键路径或引入 WebView。

**建议读本文的顺序**：0–3 全局约束及数据合同 → 4–7 代码和 JSON → 8 Markdown → 9–10 调度和宿主 → 11 任务清单 → 12 验收；13 为后续方向，不是 P0 开发任务。

## 1. 产品目标、红线与非目标

SnailDock 的优势是多 Agent、终端、Worktree 和项目上下文。代码阅读器首先应服务于研发人员快速弄清 Agent 改了什么、在什么位置、为什么改，以及核对日志、配置和技术文档。它不是浏览器中的 Monaco，也不必成为完整 IDE。

**确定架构：一个文档工作台，多个专用视图，一套源码和代码引擎。**

- 所有码源（独立文件、Markdown fenced code、Diff、Agent 输出的代码摘要）共享语言识别、语法分析、高亮 token、代码行布局及主题。不把 Markdown 整体变成代码文件。
- 默认只读、无须安装语言服务器也能完成绝大部分阅读工作；支持显式进入轻量编辑，JSON 一键美化默认生成可检查的预览，不悄悄改磁盘。
- Tree-sitter 是首选结构引擎；语言服务器协议（LSP）可选增强真正的定义、类型、引用等语义导航。二者不是替代关系。不能用文本搜索冒充语义跳转。
- 原生 Rust 管理文档和解析，通过 GPUI 自定义 Element / TextSystem / Native List 绘制所有代码行、侧边栏、弹层和树。Tree-sitter 使用原生 C 运行库、生成的语法及 Rust bindings；不要求每个依赖均以 Rust 编写，但 GUI、适配层和默认业务流程必须是 Rust + GPUI 原生，无 WebView、Electron、Monaco、浏览器、JS 引擎或 Node 作为预览依赖。可选外部语言服务器属于独立工具能力，其实现语言不影响原生预览；若用户不允许 Node 等外部运行时，禁用相应服务器即可。
- 保持现有多进程架构，不为文档预览新增常驻 daemon；不会因解析一个代码文件阻塞终端、muxd、cored 或 Shell。优先做好 UI Worker 内后台任务和统一资源预算。

Markdown 的独立目标是面向研发人员的技术文档工作台：支持日常可靠阅读、源码编写、审阅和导航，直接消费 Agent 生成的复杂 Markdown。必须保证公式、流程/架构图的语义正确（而非近似）、嵌套内容完整、原文可恢复、跨块阅读交互，以及大文档流畅。不要为原生模式降级表达质量，也不要引入 WebView 解决数学或图表。GPUI 版本服从现有项目唯一 vendor；允许 SVG 作为经过验证的被动矢量资源和必要的原生 raster。WYSIWYG、全 TeX 文档编译、浏览器级 HTML/CSS、代码执行、完整 IDE 和实时协同不在 P0。

## 2. 统一功能范围（P0 / P1 / P2）

P0 是首个可日常使用且可退役旧实现的版本门槛。P1 为增强体验，P2 为后续扩展。下列两张表属于同一工作台；相同功能只实现一次。未支持语法必须保留原文并显示诊断，不能默默省略或误渲染。

### 2.1 通用文档、源码与 JSON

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
| Git 与 Agent | 文件及行位置链接、当前 Worktree 标识、跳转历史、已有 Diff 功能不得回退，新增统一 Diff surface 为 P1；不执行代码 | 文件变更标记、行内对比、选择代码发送给 Agent、版本历史 |
| 大文件 | 快速显示源文、按层降级/分段读、明确标识未分析范围，任何预览限制不得截断保存 | 按需磁盘映射/超大数据文档列式预览 |

快捷键由 host 统一注册和本地化：搜索 Cmd+F，转到行 Cmd+L（若有冲突，按全局 keymap 分配），符号导航 Cmd+Shift+O，定义跳转 F12 或 Cmd+点击，历史前进/后退使用 host 已有导航绑定。只在预览获得焦点时生效，终端焦点下同一按键必须保持终端语义。各种状态不能仅靠颜色区分；键盘操作、焦点环、辅助功能文本及系统高对比度必须纳入验证。

### 2.2 Markdown 专有能力

| 能力域 | P0 必备能力 | P1 完善 / P2 扩展 |
|---|---|---|
| Markdown 基础 | CommonMark：标题 H1–H6、段落、粗体、斜体、转义、硬/软换行、代码、分割线、列表（嵌套/起始编号/宽松项）、引用（嵌套）、链接、图片、引用式链接 | 定义列表、扩展标记按方言启用 |
| 技术文档 | GFM 表格及列对齐、删除线、任务列表、GitHub Alert、脚注双向跳转，自动目录与锚点、相对文件链接 | YAML front matter 属性面板、显式标题 ID、跨文档引用与反链 |
| 代码 | fenced / indented block、语言识别、常用语言语法高亮、行号开关、软换行/水平滚动、复制完整源码、长代码折叠和按需展开、代码块内查找与精确源码行跳转 | 更多语言、语义 Diff 识别；不自动执行代码 |
| 数学 | 行内与块级 LaTeX、分式、上下标、根式、积分、矩阵、cases、对齐环境、希腊符号、算子、常见字体；按正确 baseline 布局；复制 LaTeX 源文 | 公式编号、交叉引用、受限宏、SVG/PNG 公式导出、结构化编辑可选 |
| 图表 | Mermaid flowchart、sequence、class、state、ER、架构常用子图/方向/样式；基础 gantt；完整节点/边/标签、多语字体、主题；适应窗口/缩放/平移/查看源文/错误定位 | pie、mindmap、journey、gitGraph、C4、architecture/其他开放能力，在兼容性测试后逐个启用；未来通过同一扩展接口接入 DOT/Graphviz 等纯 Rust 兼容后端，不引入 JS、Java 或浏览器运行时；导出 SVG/PNG、可选概览导航 |
| 表格 | 对齐、多行内容、长内容合理换行或水平滚动、可复制、超大表格虚拟化；不默默截行/列 | 表格选择、复制 TSV、列宽调整、固定表头、排序（仅视图、不改变源文） |
| 阅读 | 连续选择跨块正文、多块复制（纯文本/Markdown）、文档内搜索、命中高亮、前后跳转、目录同步、锚点跳转、返回上一处、折叠代码/章节（不修改原文） | 按可见文本/源码搜索切换、命令面板导航、阅读统计按 AST 正文统计 |
| 编辑 | 源码编辑、撤销/重做、中文 IME、括号/围栏辅助、快捷键、保存/另存、左右分栏、选中区域互相定位；仅修改源码 | 表格/链接/公式/图表插入工具、格式化（用户显式操作、可预览差异）、自动补全与诊断，P2 所见即所得 |
| 资源 | 本地图片及 SVG、相对路径/工作树语义、图片尺寸预算、灯箱、点击加载远程图片、失效清晰提示；文档链接打开现有预览 | 导出 HTML（静态安全内容）、PDF/图片、资源清单；与系统分享/打印联动 |
| 工作台 | 主工作区 / 独立文件窗口 / 单文件预览共用同一套模块；主题、字号、分栏、只读、草稿、磁盘冲突与热更新状态 | AI 流式 Markdown 消息、只读内嵌文档、项目级搜索与索引复用同一内核 |

### 2.3 独立文件、代码和 JSON 界面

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

### 2.4 Markdown 界面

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

统一模式：Markdown 默认 Preview，可进入 Source / Split，Source 是同一 session 的源码模式；旧 Rendered/Raw/Edit/Split 分别映射为 Preview/Source 只读/Source 编辑/Split。独立代码默认 Read，显式 Edit；JSON 默认 Raw，Pretty 和 Tree 是只读派生视图，应用格式化后仍在草稿。不同模式仅切换视图和用户授权，不建立第二份可写全文。

## 3. 架构、共享数据合同与技术选型

### 3.1 模块及依赖

固定五个目标 library crate，以及现有 UI crate 下的一个 host adapter。所有 source、highlight 和 code element 由通用 document/code 提供。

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
- **snaildock-markdown-gpui**：文档排版和交互；组合 code-gpui 的嵌入式 CodeSurface。Markdown 源码编辑由 host/shared source surface 适配；Markdown 文档本身的数学与图表由第 8 节约定的引擎实现。
- **snaildock-ui**：唯一宿主集成点，新增 document_host.rs（或 document_host/）。根据文件内容/扩展名或用户选择创建 Code/Markdown/JSON/Plain 等新视图，现有其它格式及 Diff 继续走原有受控适配入口，后续再升级其内部实现；共享 DocumentSessionStore、导航历史、撤销/保存协议、Worktree scope、主题和热更新。保持 ProjectDeckView 为薄路由和容器。统一共享任务池，不给每个文档建线程池，不做模块各自隐式的磁盘读取。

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
crates/snaildock-markdown/src/
    model/{document,block,inline,diagnostic}.rs
    parser/{commonmark,dialect,extension,normalize}.rs
    engine/{math,mermaid,resource}.rs
    index/{outline,anchor,text_projection}.rs
    render/{artifact,metrics,request}.rs
    export/ （P1/P2）
crates/snaildock-markdown-gpui/src/
    view.rs controller.rs theme.rs editor_adapter.rs
    layout/{paragraph,block,virtual_list,anchor}.rs
    element/{paragraph,embedded_code,table,math,diagram,image,quote}.rs
    interaction/{selection,search,links,zoom,split}.rs
crates/snaildock-ui/src/
    document_host/{router,session_store,file_bridge,lsp_broker,handoff}.rs
~~~

五个 library crate 由同一个 Cargo workspace 管理：先建立最小可编译边界，之后按需要拆内部 module；最终依赖方向与唯一 source 真源不得改变。不得把所有代码塞进另一个几万行 lib.rs。禁止 GPUI 类型出现在 headless 核心的公开类型中；禁止 markdown-gpui 与 code-gpui 双向依赖；禁止复制 upstream GPUI 成另一个版本。
所有 crate 的直接依赖白名单（正常运行依赖，不含外部工具/headless 测试）：

| crate | 内部依赖 |
|---|---|
| snaildock-document | 无 SnailDock UI/业务/daemon 依赖 |
| snaildock-code | document |
| snaildock-code-gpui | document、code、项目唯一 gpui |
| snaildock-markdown | document、code（仅为了共享 snippet/语言合同，不依赖 GPUI） |
| snaildock-markdown-gpui | document、markdown、code、code-gpui、项目唯一 gpui |
| snaildock-ui | 上述库、当前已有项目业务依赖；实现 HostAdapter |

对 headless 类型使用 immutable owned data / Arc 可共享快照。GPUI Entity、Window、ListState、GPU 等只留在 UI 适配层，不跨后台线程、IPC 或持久化。全局输入如现有 TextInputBuffer 可提取必要的通用部分或经 host adapter 复用，禁止 core 反向 import UI。文件 I/O 与任务执行由 host 注入，read-only 渲染不持有打开应用/启动进程/修改磁盘能力。

### 3.2 统一依赖选型与验证

| 任务 | 首选 | 选择依据与约束 |
|---|---|---|
| 源码 buffer 与索引 | 项目已有 Ropey；小文件 Arc 字节/文本、小改动 rope snapshots | 保留原始 bytes/BOM/EOL 及半开 UTF-8 范围；行索引和坐标转换由共享库统一 |
| 结构解析 | [Tree-sitter](https://tree-sitter.github.io/tree-sitter/) 原生 runtime + Rust bindings + language grammars | 容错 CST、增量更新、queries 与语法注入，能统一支持高亮、折叠、大纲；不等于编译器 |
| 高亮后备 | [syntect](https://github.com/trishume/syntect)（可用 fancy-regex） | 无成熟 grammar 的语言扩充高亮；缓存跨行 ParseState，不能每行从空状态处理；仅高亮，能力降级可见 |
| 语义导航 | [LSP 3.17](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/)，可考虑 lsp-types 或最小受测协议实现 | 统一能力协商、JSON-RPC、位置编码、定义/引用；不把 LSP 进程生命周期耦合到每个 View |
| JSON | 受限 native tokenizer + CST/严格校验 + token-preserving formatter；Tree-sitter JSON 提供一般高亮和结构 | 不依靠 serde_json::Value round-trip 进行无损美化。serde_json 可做结构化业务数据和普通序列化，不适合要求保留重复键/字面量的路径 |
| 原生绘制 | 现有 vendor/gpui：TextSystem::shape_line、uniform_list/list、StyledText 或 custom Element、canvas/clip | nowrap 等高行首选 uniform_list；wrap 需 display rows/可变高度；真实字体 shaping 避免中文、emoji、Tab 错位 |
| 搜索与 Diff | 本地有界正则引擎、项目已有 similar（差异模型） | 查找跨折叠与跨行；Diff 使用同 CodeSurface 分层叠加，不覆盖真实语法 token |
| 文档语法 | [pulldown-cmark 0.13](https://docs.rs/pulldown-cmark/0.13.6/pulldown_cmark/struct.Options.html)，offset iterator 生成事件和源码范围；用栈构建递归 AST | comrak 可作为参考；不依赖解析器内部 AST 作为公共模型，不自行从零实现 Markdown |
| 公式 | [RaTeX](https://github.com/erweixin/RaTeX) / [ratex-svg](https://docs.rs/ratex-svg/latest/ratex_svg/)，从数学语法生成布局和 SVG/display list | 可替换为 latex-rust 等；不是完整 TeX 文档编译。需要保留 ascent/descent/advance，公式内容正确是第一位 |
| 图表 | [Merman](https://github.com/Latias94/merman) 纯 Rust 解析、布局、SVG；优先兼容 GPUI/SVG 的 native compact 方案 | [mermaid-rs-renderer](https://github.com/1jehuang/mermaid-rs-renderer) 可对照；支持族及版本以实测清单为准 |
| SVG | [resvg/usvg](https://github.com/linebender/resvg) 受限解析与后台栅格化（必要时）；首期允许光学等价、正确分辨率位图 | GPUI vector/path 可逐步接管公式和简单图元；不使用浏览器 CSS/JS；明确过滤 foreignObject、外部资源 |

候选库的文档能力已核对，未编译或实测新模块。实施 M0 锁定一套 runtime/grammar ABI 和 Rust 最低版本，校验 grammar/query 版本、许可证、macOS arm64（如发布 x86_64 则两架构）、二进制大小和离线构建；不直接跟随 latest。构建时使用已生成的、经审查的 native grammar 源码，不在用户启动预览时调用 Tree-sitter CLI、npm 或下载任何 grammar。

M0 同时验证数学式 advance/ascent/descent、完整数学字体、中文字体 fallback、复杂 Mermaid SVG 的 text/path/marker/clip、主题、嵌入与缩放、许可证、native ABI、传递依赖与分发包体积。对 P0 图族逐个证明完整绘制语义；时序图、流程图、类图、状态图、ER 图和基础 Gantt 必须分别验证。禁止为引入 gpui-kit、gpui-rich 或其它 UI 库而制造第二套 GPUI；候选引擎不能正确覆盖时更换或补充原生后端并记录测试。

### 3.3 共享文档合同、坐标与状态机

源文件 bytes（含编码/BOM/EOL）是唯一事实来源，不通过 AST/CST/format output round-trip 恢复原文。逻辑 buffer 可用 Ropey；不可变 SourceSnapshot 由单调 Revision 标识。普通 UTF-8 文档用半开字节范围存储源文位置，另有 line index 转换 0-based byte、Tree-sitter row/byte column、LSP 协商的 UTF-16/UTF-8/UTF-32、UI 的 grapheme/真实 glyph cluster；外部显示一基行列。逻辑 UTF-8 位置与原始磁盘字节（包括 BOM 和 CRLF）之间必须具有明确转换规则。编辑保留原有换行/编码，非支持编码使用只读显示/显式转换。禁止将部分加载或替换非法字节的文本直接覆盖原文件。

~~~rust
// 示意签名：命名一致，实际所有权/async 根据 workspace 约定调整
struct SourceSpan { start: usize, end: usize } // half-open UTF-8 byte offsets
struct Revision(u64);
struct DocumentId(u64); // process/generation-safe identity, not path hash
struct ViewId(u64);
struct DocumentScope { project: Option<ProjectId>, root: AuthorizedRoot, worktree: Option<WorktreeId>, trust: TrustScope }
enum DocumentSource { File(FileIdentity), InMemory(SnippetId), Stream(StreamId), HistoricalBlob(BlobId) }
struct SourceSnapshot {
    id: DocumentId, scope: DocumentScope, revision: Revision,
    text: ImmutableText, encoding: EncodingMetadata, lines: Arc<LineIndex>
}
struct DocumentSession {
    id: DocumentId, scope: DocumentScope, source: DocumentSource,
    current: Arc<SourceSnapshot>, saved_revision: Revision, disk_base: DiskVersion,
    edit_history: EditHistory, state: SessionState, capabilities: Capabilities
}
enum SessionState { Loading, Clean, Dirty, Saving, Conflict, ReadOnly, Failed }
struct SourceSelection { anchor: SourcePosition, focus: SourcePosition }
struct ScrollAnchor { byte: usize, affinity: Affinity, node: Option<StableNodeId>, intra_line_px: f32 }
struct EditTransaction { base_revision: Revision, operation_id: OperationId, edits: Vec<TextEdit> }
struct JobKey {
    doc: DocumentId, revision: Revision, view: Option<ViewId>, generation: WorkerGeneration,
    config_epoch: u64, request_id: RequestId
}
~~~

独立文件无项目/Worktree 时由 host 分配明确的外部授权 Scope，不伪造项目或 Worktree；相对资源按源所在目录解析。实际 session 需要组合 dirty/conflict/pending save 等旗标，不能仅靠互斥枚举吞掉“Saving 时又编辑”的状态。DocumentSessionStore 由 host 持有；同一文件在同一 Worktree 多窗口共用一个逻辑 session 和编辑历史，每个 ViewId 单独保存缩放、位置、折叠、搜索、模式。即使路径或当前选择相同，也不能复用其它 scope 的授权/语义；物理文件别名锁包含 inode/device 或等价身份，避免不同逻辑身份双写。DocumentId 的运行期身份与持久 FileIdentity/restore reference 分开，不能持久化进程内裸指针。源文修改通过 EditTransaction、writer token 和基线 Revision 检查，单调生成新 Revision，提供 offset mapping 和 undo/redo。Undo 同样产生新 Revision，内容相等时可用 digest 判断 clean。

状态流程：Loading → Clean/ReadOnly（失败 → 明确 Failed）；Clean + edit → Dirty；Dirty + Save(rev N) → Saving；保存成功仅确认 N，若已有 N+1 保持 Dirty；失败保留 Dirty、磁盘变动则 Conflict。保存、格式化 apply、task checkbox 等全部受同一写权限和冲突合同约束。视图操作不能生成 dirty；恢复引用不可用时保留旧草稿及明确错误。

### 3.4 宿主命令、事件与后台协议

~~~rust
struct OpenDocumentRequest {
    scope: DocumentScope, source: DocumentSource,
    reveal: Option<SourcePosition>, mode: ViewMode, capabilities: Capabilities
}
enum HostIntent {
    OpenDocumentLink(LinkTarget), OpenExternalUrl(String),
    LoadResource(ResourceRef), ShowImage(ResourceId), Copy(ClipboardPayload),
    Save(SaveRequest), SaveAs(SaveRequest), RequestPermission(PermissionRequest),
    PersistViewState(ViewState), SemanticRequest(NavigationRequest),
    RevealInFileTree(FileIdentity)
}
enum DocumentEvent {
    RevisionChanged(Revision), DirtyChanged(bool), Conflict(DiskVersion),
    SelectionChanged(SourceSelection), AnchorChanged(ScrollAnchor),
    DiagnosticsChanged(Revision), SaveCompleted(SaveResult)
}
~~~

所有 intent（包括读资源、语义导航和保存）携带 doc/view identity、scope、revision、op/request ID、来源、Worker Generation。host 校验权限及身份后执行 I/O，响应按操作上下文路由；UI 结果校验必要的 layout/engine epoch；与当前状态冲突时拒绝或按合同处理，而非应用到切换后的新文件。保存回调与普通渲染 job 不同：即使视图已关闭/已到新 revision，也要把已确认完成的原操作记录到正确的 session/恢复状态，不能丢失已执行的写入确认或重复提交。权限失败、拒绝、取消、超限和 stale 都有明确状态。View 层不得直接创建文件服务、发网络请求或启动进程。

## 4. 语言注册、结构分析与扩展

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

## 5. 代码阅读器：语法模型与原生交互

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

## 6. 代码跳转及 LSP 语义导航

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

## 7. JSON 专项：严格解析、无损美化与树形浏览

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

## 8. Markdown 专用内核、公式/图表与 GPUI 排版

### 8.1 方言、语法优先级与容错

- 默认 CommonMark + 明确选取的 GFM 扩展 + Math + Mermaid 扩展。固定解析器版本、方言版本和兼容测试样例。
- 数学支持 `$...$` / `$$...$$` 与 `math`、`latex`、`katex` fenced block。面向 AI 文档，按扩展规范支持 `\(...\)` / `\[...\]`。后两者如果库不提供，使用有源码位置映射的词法扩展处理，不对整篇做全局正则替换；不在代码、转义、链接 URL 或 HTML 字面块中识别公式。孤立美元、货币（如 $5）、未闭合公式保留文本。用文档方言测试界定歧义策略，不能把任意美元成对内容全当公式。
- HTML 不执行。P0 对常见安全语义（br、strong、em、sup/sub、details/summary 等）可转换为已知原生节点；未实现的 HTML 显示字面源码或显式折叠警示。禁止 iframe、script、事件属性、外链样式和任意 CSS 布局。原始 Markdown 不变。
- 代码语言和 diagram info string 统一解析，可支持 `mermaid title=...` 等受限属性，但未知属性不得被解释成命令。语法未知 → 原始源码；图表解析失败 → 明确“未渲染” + 行列诊断 + 重试；部分解析不允许以完整图的名义成功。
- 大文档可显示部分且有“已加载 N/M、继续加载或打开源码”说明，原始文件/复制不能截断。通过资源预算防止 OOM，不把上限当作语法限制。明确当前预览的修订版本，防止编辑中把旧内容当成新版。

补充：规范固定 GFM Alert/footnote/数学扩展的具体行为；标题 slug 规则包括重复项、中文、百分号 fragment 的测试。安全 HTML 支持是有限语义转换，未支持标签应可见原文；不要求浏览器语义。数学与 Mermaid 的 P0 能力按第 2.2 节矩阵逐项验收，不允许只做 fallback 就算已支持。

### 8.2 语义模型与源码映射

- `SourceSnapshot` 持有原始 UTF-8/Rope，生成单调 Revision；原始 bytes、换行与编码信息保留，不能通过 AST round trip 还原源文。
- `MarkdownDocumentSnapshot` 是同一 Revision 的不可变递归语义树，在后台构建，UI 只接受匹配文档身份和 Revision 的结果。
- `ViewProjection` 将语义树投影为适当粒度的布局行/块：代码分段、表格行、长段落等。投影是一次派生，不影响文档结构。渲染缓存不能成为源文真源。
- AST 节点使用半开 UTF-8 字节范围（`start..end`），同时记录内容范围和完整语法范围。行索引可转换行列、字节和 grapheme 边界，UI 选择不得切断 UTF-8、组合字符或 emoji。对转义和合并文本保留 piecewise 源码映射，不假设显示 UTF-8 等于源码偏移。
- 稳定 NodeId 是编辑前后逻辑对象身份，不是以当前行号或纯内容 hash 作为唯一 ID。同内容多个段落需区分。通过 edit map + 前后相邻匹配复用 ID，不能匹配时回到源码锚点。异步重算的 ID/范围与最新快照一致。

### 8.3 Markdown AST/API（非最终 Rust 签名）

```rust
// SourceSpan / Revision 由共享 document crate 提供
struct NodeId(u64);

struct MarkdownDocumentSnapshot {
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
    Code(CodeSnippet),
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

### 8.4 解析及扩展注册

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
    // 代码 token 仅由共享 code engine 返回；不另建 Markdown 高亮 artifact
    Fallback { raw: SourceSpan, diagnostic: Diagnostic },
}
struct InlineMetrics { advance: f32, ascent: f32, descent: f32 }
```

布局/渲染请求必须携带文档 ID、Revision、NodeId、引擎与方言版本、约束宽度、字号/字体、主题、比例和预算。缓存可以复用相同源码的纯排版结果，但发布到 UI 必须满足当前版本和节点身份。不能只凭 hash 判定显示哪个节点。RenderArtifact 只代表正确准备的产物，不代表已经画在窗口上。

### 8.5 数学排版

真正的数学式布局分为 Parse → Math AST → box/layout → glyph/path draw。RaTeX 提供数学布局能力；初版用带字体轮廓的 SVG，必要时由 resvg 后台 raster，再由原生 GPUI Element 展示；进一步直接消费 display list 使用 GPUI 字形、quad、路径绘制。对常用 glyph 使用字体缓存，避免每帧提取矢量。

必须实现行内公式作为一个有 width/ascent/descent 的不可拆分行内对象；普通文字与公式共享各行的基线，段落高度取同一行最大的 ascent/descent，不能伪造 Unicode、用整段图片或以 flex 简单拼接导致换行不正确。公式宽于视口时保持可读，可水平滚动/切换块级查看；长块级公式支持对齐、缩放、复制和水平滚动，默认不裁断。色彩和字体来自主题/用户设置，缓存支持 Retina 缩放。源公式有 selection/hit test 的原子范围，初版不做字形内部光标，复制原文应可还原。

### 8.6 Mermaid 图表

Merman 负责“语法树/语义 → 布局/路由 → 稳定 SVG”。GPUI 负责文档布局、适宽、拖动、缩放、交互和真正在屏幕上绘制。不能手写边列表代替图，也不能假定支持所有 Mermaid.js 特性。

方案使用安全、可离线的 SVG profile，禁用 HTML labels/foreignObject 与任意 click 脚本；使用原生文本/字体轮廓或在不能等价渲染时回退。中英文混排需有字体回退及 text measurer 验收，标签不应被裁切。对于图表不受当前后端支持的语法（样式、交互、节点形状、布局等），显示明确诊断而不是无提示省略。只有所有必要节点与关系均被解释时才可标记成功。SVG 产物受控验证，支持保留视图 zoom/pan 作为 ViewState，切换源文后按同一 NodeId 与 artifact digest 重用相机状态。

测试重点：链式边、多重边、子图、环、分支、虚线及双箭头、状态/时序/类图/ER 标签、孤立节点、图中数学、长中文名称。图表不只是视觉快照，优先断言输入产生的节点及边语义正确，然后再检查布局不重叠、不超界；合法 SVG 输出仍不证明语义正确。

### 8.7 代码、表格、图片与图像后端

代码块 token range 与源码精确映射，跨行多行注释/字符串按同一高亮状态续算；不逐行独立猜测语法。将长代码块投影成虚拟子行/段，chunk 必有真实 source span 和持续高亮状态。代码复制包括隐藏部分，折叠不丢内容。内联代码使用等宽字体和真实文本宽度，避免额外空格被复制。

表格根据列对齐、最小内容宽与用户设定计算同一套列宽，所有行共享统一 geometry；宽表内滚动，表头稳定，多行单元格正确换行，行级虚拟化不能独立重新计算列布局。首版支持图文混合但对超复杂单元格设预算并提示。

图片资源先解析、授权/检查、取得尺寸，再由背景加载器受限解码。UI 立即渲染等比例占位，完成后只更新相关块高度并维护滚动锚点。SVG 图/普通图片可共享图像资源适配器，但校验策略和缓存键应区别文件/内嵌资源。对选区复制/导出不需要提前生成整篇大图。

### 8.8 文本排版不是 flex 拼图

普通文本由 GPUI TextSystem 塑形与换行；根据样式范围合成字体、前景/背景、强调、删除线和链接。公式、图片、小型组件作为 inline box 插入行排版，保有尺寸与基线。建议分成三个层级：

1. **BlockLayout**：给定内容宽度和主题，求段落/标题/引用/列表/代码/表格等块的高度、内边距、命中边界，并产生绘制输入。
2. **ParagraphLayout**：从富文本 run 和 inline box 构建行；测量文字及原子对象，考虑 Unicode line breaking、双向文本、grapheme、字体回退、混合基线、超长单词处理。普通文字优先复用 GPUI 的换行/塑形；含公式、行内图片的复杂段落由自定义 Element 进行 line composition，不能把每段 run 分隔成上下独立 div。
3. **InteractiveGeometry**：行框、glyph/cluster 的显示范围、映射到源范围的 hit regions、链接、选区、折叠状态。GPUI prepaint/paint 只消费当前已准备的布局和可见元素；不得在这里进行大规模解析、读文件、网络、公式排版或复杂图布局。

布局中的逻辑坐标与 GPU 物理像素分离。字体/缩放/窗口宽度变化使关联的 LayoutKey 失效，而 AST 不变。字体测量需要调用 GPUI 时，只在 UI 线程增量、按可见预算处理，纯排版核心与 SVG 等昂贵部分提前在后台做。首版不承诺脱离 GPUI 实现一套完整独立文本引擎。

### 8.9 可变高虚拟列表与稳定滚动

GPUI 的 `list/ListState` 已支持不同高度的虚拟列表（项目 vendor 源码可查 `vendor/gpui/src/elements/list.rs`），使用它作为首选。不能把整篇文档变成一棵巨型 div 树，也不能渲染到单张全页位图。对超大单块再进行二级投影，如 ParagraphLineGroup、CodeLines、TableRows，使单块过大时仍可按需布局和渲染。

- `LayoutItemId=(NodeId, part_id)`。缓存估算高度与实际测量值，变化用 splice/reset 的必要区域通知 ListState（必须使用当前 vendor API 验证），不能让不可见 item 高度自行变动却不通知列表。
- `ScrollAnchor=(NodeId, source_byte, offset_in_line_px)`。保存最靠近视口顶部的可见源码位置和局部偏移；重排、折叠、字号、窗口 resize、内容增删、图片加载时重新映射到新布局，补偿上述锚点之前的累计高度变化。
- 大量内容刷新批量提交，按可见区和 overscan 计算，一次 frame 的 UI 任务有预算。拖动窗口边缘时适当合并尺寸变化，最终准确布局。用户主动滚动优先于旧的异步恢复请求。
- 为渲染状态附 `Pending/Ready/Stale/Error`。后台更新期间保留上一份正确画面或带尺寸的占位；若正文正在编辑，显示“预览正在更新”。不得在一次失败后清空整个文档。

### 8.10 选择、查找、导航是统一的文档坐标系统

文档选区由 `anchor/focus` 两个逻辑位置（源 byte / node + affinity）表示，与当前可见 GPU 块无关。拖动越过虚拟块、自动滚动、Shift+方向键、Cmd+A、双击词、三击段落的统一事件在视图 controller 管理；绘制时由每个可见块计算与选区相交的部分。同样的 hit region 用于链接、查找和上下文菜单。禁止用独立组件各自模拟一个选择器，导致跨段复制断裂。

- 可以复制当前选区“可见纯文本”或“对应 Markdown 源码”，公式/图表视为一个原子选取对象，不把图的节点阅读顺序误作 Markdown；复制完整代码、公式、图表时直接使用对应精确 source span。表格可选复制 Markdown 或 TSV，折叠内容需明确是否包含。
- 搜索建立两种投影：源码投影用于精确语法/代码检索；可见文本投影用于日常读文档。处理 Unicode 大小写、文字跨 run、软换行、脚注以及代码匹配，返回所有命中范围和 Revision。没有匹配时显示空结果；上下箭头/Enter、Shift+Enter 可循环跳转，将目标块滚到可见区域并高亮活动结果。
- TOC H1–H6、自动/显式 anchor、重复标题 slug、脚注、相对文档跳转均基于统一索引。标题 ID 方言明确，支持文件名#anchor 与同文档#anchor，不丢失 fragment，使用已验证 URL/path。返回栈只存文档身份与简洁 anchor，不存 AST。源码行号定位应精确到对应 block/子行，不是粗略定位围栏头。
- 正文、代码、表格、公式、图表用原生 accessibility role/label/value/动作暴露，对图表提供可选文字描述和错误内容；键盘可操作工具条、查找和目录。不能以图像化替代文字可访问性。

### 8.11 源码编辑与 Split

SourceEditor 与 Preview 共享一份 DocumentSession 的 SourceBuffer，不复制第二份可写全文。编辑只经 SourceBuffer 应用可逆命令和 EditMap，产生 Revision。Preview 永不主动改写正文；勾选 task、格式化、插入图表等若能改变源文，也必须发出明确 edit command，检查权限、记录 undo、提供源 diff。SourceEditorAdapter 可用项目现有成熟通用输入组件，但需要补齐源码行布局、IME preedit、选择、行号、syntax token、水平滚动、软换行和 UTF-8 映射。输入法组合中文字未提交的 preedit 不纳入解析或源文持久化。

Split 允许两个方向的定位控制，每次只存在一个主动滚动源，带 monotonically increasing sync token 和 origin，防止 A 更新 B 后 B 再触发 A 的回环。编辑时光标行变更可以轻量定位现有 source map；实际预览同步等待对应 Revision，不能用刚过时的行范围强行跳转。只在用户启用同步时自动跟随，允许独立浏览预览。全篇或部分编辑提交由统一 undo/redo 管理，不在来回切换 Source/Preview 时清掉编辑历史。源与预览一同保留当前选择和不同滚动位置。

### 8.12 共享代码块和未来专用视图

Markdown 保留独立 AST 和虚拟块布局。但是 code block 从 Markdown 语法中提取**逻辑内容**与源文映射：围栏、quote/list indentation、被去掉的前缀/转义和换行必须建立 piecewise SnippetSourceMap；不能简单用 block.start + local_offset，尤其是嵌套列表/引用。CodeSnippet 标识由 DocumentId + stable Markdown NodeId + Revision + language + content digest 组成，重复内容块仍是不同位置。

- Markdown 生成 CodeSnippet（文本、language hint、line offset / source span map、read-only capability）；code core 分析；code-gpui 提供 Standalone / Embedded 两个 presentation mode。Embedded 不启动 LSP、不将 snippet 注册为真实项目文件、不自动写入、不产生真实 Definition 假目标。点击“打开独立阅读”使用同样的 snippet id/source map，允许复制或跳回 Markdown 源码。
- Markdown 大量小块只按可见范围优先分析，内联代码不建 parser 每行；长代码块通过 parent virtual list 分解为 code rows/chunks，避免一个 nested list 申请无限高度和双重垂直滚动。用户选择跨普通段落与代码块时，Markdown selection controller 调用 code surface 几何及 range 映射，由父文档负责统一滚动/选区/复制；代码块内横向滚动独立。
- 带 json fence 时可显示“美化预览”，只返回只读格式化片段；除非宿主提供明确的 Markdown 源文编辑事务，不允许把美化文本直接写回围栏。数学/Mermaid 等语义 fenced blocks 仍由 Markdown 专用模块处理，源码查看可复用 CodeSurface。
- DiffView（建议 P1）左右或统一视图共用原生行布局、token、查找、复制和位置跳转；DiffSource 有 before/after revision/side，语法必须分别在完整 before/after 上分析，不能把 hunk 行独立解析；Git 基础版本、工作区草稿含义由 host 提供。Deleted/Added 稳定 span 和真实行号分别映射；跳转目标默认明确选择当前版本，不误打开改动前的行数。
- 统一 FilePreviewRegistry 后续可扩展 PDF（原生 PDFKit 适配或 Rust 渲染）、图片、CSV/TSV 表格、日志、Notebook 数据（静态，不执行 cell）、二进制 hex、独立 SVG/图表。各专用视图仅依赖必要的 source/capabilities，不将所有格式塞进 Markdown AST 或 CodeSurface，不让可预览文件类型自动获得执行权。

**避免过度共享**：通用 document 是 identity、source、revision、search/navigation/session 合同，不是万能文档 AST。JSON CST、编程语言 CST、Markdown AST 独立；各自专有的树、虚拟布局和派生 artifact 不合并。共享可复用能力，而不是抽象每个 renderer 的所有内部细节。

### 8.13 嵌入式 CodeSnippet/CodeSurface 合同

~~~rust
struct CodeSnippet {
    id: SnippetId, parent: DocumentId, node: StableNodeId, revision: Revision,
    language_hint: Option<LanguageId>, text: ImmutableText,
    map: SnippetSourceMap, capabilities: ReadOnlyCapabilities
}
struct SourceMapSegment { local: SourceSpan, parent: SourceSpan, mapping: MappingKind }
// MappingKind 必须表达直接对应、去除前缀/CRLF、转义投影等；
// 不可把不同长度的范围当恒等映射
~~~

CodeSurface 至少提供嵌入与独立两种 presentation，接收相同 snapshot/token/folds、可设置外部 viewport、报告行布局/高度/geometry、触发 Copy/Reveal/Focus 等 intent。嵌入父级 Markdown 的布局/选择/垂直滚动由父 controller 统一管理，独立 surface 使用自身列表；内联代码走等宽文字，不为每个 span 建语法分析任务。对 Source 模式复用 CodeSurface/通用编辑适配器，可用 Markdown language pack 高亮源文，但 Preview 的 CommonMark/GFM AST 始终由 Markdown parser 生成。为每个 snippet/chunk 保存精确源范围；对非连续片段，以映射段序列返回父 selection/定位。覆盖 120 行长块、第 90 行定位、重复块、嵌套列表/引用及 LF/CRLF。

## 9. 统一后台调度、缓存、预算与性能

最重要的测量目标是 **time-to-first-readable**（原文可滚动可选择）与 **time-to-analysis-ready**（高亮/折叠符号已就绪）分开，不能为等待全世界索引卡住打开文件。

~~~text
Open(scope, file)（host 后台 I/O）
  → 快速 SourceSnapshot / LineIndex → UI 首屏 plain
  → Language detect → 可见区优先 → token / outline / folds
  → 补齐可见区外分析 → 可选空闲语义服务
  → 结果仅在同一 doc/revision/language/query epoch/generation 合并
Edit / external reload → new revision → cancel/coalesce → incremental or full parse
~~~

- 文本文件检测先读有界 header，小文本可快速完成；不在 render()/selector 回调中同步读文件、跑 parser/query、格式化、Git、LSP 通信或启动外部进程。代码编辑防抖约 40–100ms，Markdown AST 解析防抖约 80–150ms，首次打开和导航需求立即优先。所有异步 job 带 DocumentId、Revision、语言和分析配置 epoch、JobId、Worker Generation。UI 线程只提交结果及构建当前 viewport geometry；旧结果不得覆盖新文档，高亮 Pending 时安全 plain。
- 后台任务池与 Markdown 的公式、图表共享总资源预算（初始 2–4 CPU workers，根据机器调节，结构分析通常 1–2 并发，重图/重 JSON 限流），焦点窗口用户操作 > 可见区（包括 Markdown snippet）> 近视口预取 > 后台分析/导出；同时可见窗口公平调度。取消必须贯穿 I/O、parser（采用锁定版本支持的 progress callback 等）、query、format 和搜索；有些原生外部语法 scanner 可能不合作，不可假称取消可立即硬终止，采用超时/限并发并在验证失败时禁用有问题 grammar；将来必要时把重任务放到按需 helper，而非先新建 daemon。
- 缓存分层：source+line index（按 session 引用，dirty 不驱逐）→ CST/语法产物（DocId/rev/language/grammar/query version）→ theme mapping（主题 epoch；主题切换不 reparse）→ line layout（source span/font/features/width/tab/wrap/scale/style generation）。每层按字节 budget 和 LRU，CPU 产物可跨 view 复用；GPUI glyph/layout 与纹理由适当线程、窗口/scale 管理。不得按纯 hash 或路径推定文档身份；共享缓存只共享内容安全的部分，Worktree/LSP 结果绝不跨 scope。
- viewport scroll 只 shape 可见行及 overscan（初始 1 个 viewport），不因后台完成一个文件就全工作台 notify。滚动、折叠、主题切换、window resize、JSON 树展开保持源锚点，避免跳顶部。仅有相关文档变化时 re-render。
- 大文件采用分档；建议初始阈值：≤2 MiB 且 ≤100k 行完整分析；2–10 MiB 或更长文件先 plain，按语言与预算决定是否全树/高亮；>10 MiB 默认只读分页/段读，异步行索引，用户可请求有限范围分析；超大文件不盲目加载全部或向 LSP didOpen 巨大内容。不能只解析片段就声称全文件语法准确（跨行 state），区间高亮无上下文时明确 plain/partial。巨大 JSON Tree 在 strict 全文验证或索引可完成时才提供，超限便明确禁用。
- 预算示例（M0 实测后调整而非承诺）：源码支持读写及恢复上限与阅读分析上限独立；单次 JSON 美化初始 5 MiB/嵌套深度 256/输出上限 32 MiB，重复键与节点数按预算；单行 16 KiB 以上进入分段 layout，单文件解析查询设时限及 max captures，CPU 语法/布局 cache 与 Markdown 共用第 9.3 节 256 MiB 总预算；dirty 草稿和原始文件 bytes 不作为可丢弃的 cache。达到预算明确展示降级原因；绝不自动用部分文档覆盖原文件。对超长一行的 minified JSON 先验证/美化后台再显示 Pretty 多行，可独立取消。

上述阈值可经 fixture 与真实项目测量调整，要记录实际内存规模（含树/CST、buffer、snapshot 历史和 GPUI 缓存），不是只看缓存计数。

### 9.1 Markdown 编辑和按块发布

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

### 9.2 统一缓存分层

| 缓存层 | 内容 | 失效条件 |
|---|---|---|
| Source / AST | 文档快照、段落、节点索引 | 文档 ID + Revision/内容摘要 + parser/dialect 版本 |
| Semantic artifact | 数学 box/display list、Mermaid 布局、代码 token | 节点语义源码/宏或配置环境 + 引擎/语法版本；依赖字体测量则纳入字体、宽度 |
| Layout | 行布局、可见块高、命中区域 | AST 节点及 revision 映射、宽度、字体、字号、缩放、主题影响布局的部分 |
| Raster/GPU | 纹理、路径 | artifact identity、物理尺寸、device scale、像素格式、主题/字体及渲染后端版本 |
| Resource | 本地/远程图像内容和 dimensions | 规范化路径、文件版本/摘要或 HTTP validator、策略版本、授予权限的 scope |

同内容的纯计算产物可以跨视图共享（无隐私泄漏前提），ViewState/滚动/选择不能共享。文件资源缓存必须以隔离的 Worktree/根授权范围为键，防止错误复用另一项目的文件。LRU 按实际持有字节估算及上限分级淘汰，优先保留可见与焦点文档，不整表 clear，不无限累计；磁盘缓存默认仅存无敏感或经允许的内容，草稿及私有代码不作为公共持久缓存。日志仅记录计数、时间、节点类型与无敏感错误。

### 9.3 共用保护参数

以下初值与上面的代码/JSON 阈值合并使用，不能叠加成各自独立的总缓存或线程池。共享 CPU 缓存初值 256 MiB 总量（Markdown artifact 与图像 CPU 部分初始最多 128 MiB），按测量调整；GPU 单独预算，不含不可丢弃的脏草稿。不会因缓存满而写回部分内容。

下面是测试与保护参数初值，不是实测指标或对所有设备的承诺：

- 正常预览容量目标 ≥1 MiB，编辑正常容量至少 1 MiB；更大文件用资源预算、渐进式预览/按需打开，不悄悄截断或在截断文件上执行保存。大文件超出完整解析能力时明确受限显示并提供下载/原文，不承诺完整打开任意文件。
- 后台解析/排版并发初值共 2–4（根据 CPU、终端负载调整），复杂图表初始最多 1–2 并行。解析节点数、嵌套深度、公式宏展开次数、输入长度、图节点和边、SVG path 指令、资源像素数都有可配置硬上限，避免深递归和病态表达式；正常复杂文件不因一个破图无法阅读。
- 单资源初始最大 4096×4096 或约 16 MP，RGBA 不超过约 64 MiB；结合 vendor GPU 设备实际纹理限制，超出时切片或按需重渲染可见区域。整体共享 CPU 缓存初始 256 MiB，Markdown artifact/图像 CPU 部分初始最多 128 MiB，GPU 缓存独立预算，统计共享 Arc 引用避免重复估算；超预算需淘汰、降级或暂停后台工作，而不是丢正文。
- 初始对文字、图表、公式输入分别设置可测资源上限：示例 128 层嵌套、2000 个图节点/4000 边、数学源 16 KiB、图表源 256 KiB；这些只是试运行值，需以正常文档语料、病态输入和设备测试调整。禁止无边界递归、宏展开、下载或同步等待。预算撞限的块应保留源码以及明确诊断。
- 预渲染队列长度有限，持续 typing 时旧 Revision 可跳过，不积压几十份整篇文件。关闭/切换项目时取消非共享任务。对线程无法立即中止的后端单独限流，不能在 UI 上等待。

## 10. 宿主集成、文件安全与三层热更新

现有工程在 Cargo workspace 使用 vendor/gpui 0.2.2、Ropey、serde_json 等。ProjectDeckView 有 EmbeddedWorkspace / PersistentFilesWindow / StandaloneFilePreview 三类 host 场景，current_deck_root() 提供当前实际目标根。surface_protocol.rs 中 HandoffEnvelope 具有可版本化 sections，DeckDraftSnapshot 包含 window_id/file_path/unsaved_content/cursor_offset/scroll_y。这些只是新模块对接面，不复用旧代码预览的内部实现。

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
- 每次保存基于显式 source revision 和磁盘版本（mtime/size + digest；必要时 identity）。在写回前校验权限/文件身份是否变化，锁定本次 write operation；应用已有同目录 temp + 完整写入 + atomic replace 流程，必要时保留文件权限元数据；失败不清 dirty。注意外部进程无法凭应用锁完全排除竞态，应尽量用文件句柄/同目录约束和临近校验降低 TOCTOU，不能承诺无条件 CAS。若有更新 revision，保存成功只更新被保存版本，后续稿仍 dirty。
- clean 外部变化：后台刷新，依 edit map 或行内容上下文恢复锚点、fold/selection。dirty 外部变化：标明冲突，提供比较/重载（确认弃稿）/另存/明确覆盖，不静默 reformat 或覆盖。Close/切换/重名/删除沿统一保存/放弃/取消行为。
- Markdown、代码、JSON、配置、Diff 一律当不受信任数据。不执行源文、HTML script、JSON value、Markdown code fence 等；粘贴或查找同样安全。仅用户明确授权的可信外部工具才运行（例如 LSP）。拒绝越权路径/URI、../../、symlink escape；读取外部依赖时使用 host 单独授权并保持只读。控制字符/方向控制影响代码可读性时提示，可显示不可见字符而不改源文。
- clipboard/export/Agent 附件必须由用户发起，默认不上传；用户查看 .env、API payload 等敏感代码时不把文本、格式化内容、请求等写入诊断日志或遥测。资源限制和错误可记录长度、耗时、类型，避免完整内容。

### 10.2 热更新、窗口切换及故障恢复

在 HandoffEnvelope 增加共享 DocumentSessionSnapshot 与按 view 的版本化 CodeViewSnapshot/MarkdownViewSnapshot（或同一 section 的 discriminated variants）；注册独立 schema/tag 并兼容旧 DeckDraftSnapshot。示意字段：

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

必须分别验证三个 host 场景的跟随/锁定当前项目选择、路径定位、切换视图、草稿恢复及关闭行为。补充宿主能力：灯箱、系统链接、文件选择、另存导出通过统一 HostIntent；Task checkbox 等可修改源码的动作必须有写授权和可逆 transaction。默认 Markdown 远程图禁用网络，host 显式授权后才读取。

### 10.3 热更新迁移及兼容补充


- 快照加 versioned section/tag，兼容旧版 DeckDraftSnapshot。新旧字段映射表至少包括 file_path/身份、window_id/ViewId、unsaved_content、cursor_offset（确认单位）、scroll_y（旧像素值仅作近似锚点）、旧模式和新模式、zoom/wrap。对新版回滚到旧版，按现有 envelope 兼容协议产生旧 reader 可读的原文草稿和最小 view 状态；不要仅因旧端忽略新增字段就断言草稿可恢复。
- 新快照补全 Markdown 当前模式、左右滚动 anchor、split ratio、TOC 折叠、公式/图表 zoom/pan（按 NodeId 与 source digest）、代码 fold/wrap、JSON Tree state 与导航历史。不可恢复的派生状态采用安全默认，不损失原文。
- 同进程多窗写锁、跨 Worker Generation fence 和写 operation ID 要由 host 一致管理。接管前验证全部草稿/路径/授权、未完成保存和 IME/输入状态；不能确认安全则延迟交接或拒绝无感切换，保留旧侧可用。成功后新 Worker 获得唯一写权，旧侧撤销后才执行写入。
- 兼容性必须实测：旧→新、新→旧、同版本 Worker reload、失败 rollback、完整退出重开；实际 macOS 窗口保持工作区和终端会话。使用隔离 source/app/data/socket，不升级运行中用户实例。


### 10.4 未受信任的文档、路径和资源

尤其因为 Agent 生成文档、外部仓库和网络文档都可能夹带恶意指令，展示不等于执行。

1. **无执行**：Mermaid click/JS、HTML script、SVG 外部引用、LaTeX shell escape/外部文件读取、运行代码块、自动复制至终端或执行 shell 一律关闭。未来“运行代码”必须另走 Agent/终端授权工作流，不属于 Markdown render capability。
2. **路径与 URL**：默认相对路径以当前 Markdown 文档所在地解析，保留 fragment；仓库根用于授权边界而非模糊搜索同名文件。规范化后确认在授权 root 内，绝对路径、父目录、symlink 跳转出界必须由用户明确许可，不可自动读取。安全读使用同一已验证文件句柄或同等 TOCTOU 防护，避免检查后重定向。未知 scheme、file:// 越界、data URI 超大等阻止并提示；外部 http/https 链接只在用户点击时交给 host。内部链接不隐式执行命令或打开外部应用。
3. **远程图片**：默认占位与点击加载，或用户明确选择的可信范围配置；Web 请求不携带本地会话凭证、cookie、referer、私有路径；仅 HTTP/HTTPS，限制 redirect、超时、传输及解码尺寸，校验 DNS 解析与实际连接地址，防止 private/loopback/link-local/rebinding 路径及重定向绕过。不要为关闭隐私默认而偷偷使用系统浏览器或代理。不可信 SVG 不加载任何外部资源，禁 script、foreignObject、外链字体和嵌套过深实体。
4. **资源授权随视图**：Worktree 切换和窗口关闭时收回 scope/订阅；缓存命中不能绕过此前授权。导出 HTML/PDF/图像默认保留用户明确选择的资源范围、禁止执行内容及嵌入敏感绝对路径，不默认联网或上传。
5. **异常与保全**：坏文件/错误宏/恶意图必须落在局部诊断块，不导致 Worker panic、不影响其他 Agent。结构解析最大深度、字节/节点预算、有限输出像素及有界 scheduler。未知结果不重复执行 Host 保存/编辑命令，IO 操作有唯一 ID 和确认。记录敏感文本最少化。

## 11. 实施任务 DAG、迁移与旧代码退役

### 11.1 启动前基线与代码定位

当前已知基线源文件位置（执行时重新用 rg 查找调用关系，若文件已改名则追踪真实入口，而非机械照行号改）：

| 路径/标识（crates/snaildock-ui/src/，除另标注） | 改造职责 |
|---|---|
| deck_view.rs：ProjectDeckView、DeckHost、current_deck_root、open_file_in_deck_preview、ensure_deck_markdown_cache、reset_deck_markdown_list_layout | 由 document_host 接管 session、请求身份、scope 和视图路由，去掉专属缓存/布局职责；保留文件树及工作区容器 |
| deck_editor.rs：read_preview、save_markdown；现有草稿、冲突及 write_atomic | 提取/复用通用文件读写与原子保存；转为 document session + revision/write capability 的受控调用；保留通用文件行为 |
| drawers.rs：Markdown 预览和 TOC、CodePreviewMetrics、pixel_x_to_char_col、extract_code_selection_text、旧 code selection 以及渲染行逻辑 | 分流入新原生 view；由真实 shaping + SourceSelection/DisplayMap 替代按固定 cell width 推算；保留其它媒体、CSV、Diff、抽屉 UI、现有共享动作 |
| markdown_ast.rs：parse_markdown_document、render_markdown_virtualized | 旧语义、布局、缓存仅作为对照。新 headless AST 和 GPUI renderer 到位后移除旧专属调用 |
| diagram_math.rs：MermaidPreview、近似数学/图表逻辑 | 替换为经验证 RaTeX、Merman 原生排版和诊断；查找全量引用后只删旧专用功能 |
| files_window.rs：FilePreviewWindowView；deck_view.rs 中 EmbeddedWorkspace、PersistentFilesWindow、StandaloneFilePreview | 单文件/跟随/锁定和主工作台均接同一 FilePreviewRegistry、session store |
| text_input.rs、lib.rs、workspace 相关 keymap、主题及状态 | 窄适配输入、IME、撤销、全局快捷键与工作区恢复；只在文档焦点消费事件，不影响终端输入 |
| crates/snaildock-domain/src/surface_protocol.rs：HandoffEnvelope、DeckDraftSnapshot；WorkspaceUiRestoreState 及 Shell/Worker 恢复逻辑 | 增加版本化共享 session/view snapshot，兼容旧 envelope；保持 Tier 1/2/3 边界及世代写 fence |
| vendor/gpui/src/elements/{uniform_list,list}.rs、vendor/gpui/src/text_system.rs | 以当前源码 API 实现 viewport、hit testing 和混排行内布局；不换 GPUI 或引入页面 runtime |
| Cargo.toml / Cargo.lock、现有 workspace 测试 | 注册五库、锁定依赖；集成负责人验证最终候选，不能不同分支各自随意 bump |

基线先执行只读检查：git status --short、git branch --show-current、git rev-parse HEAD、git worktree list、cargo metadata --no-deps --format-version 1；记录基线工作区/编译 profile、系统/机器，测三个宿主的现有打开/读取/保存/切换与当前测试。若设独立 CARGO_TARGET_DIR，避免与用户运行构建锁竞争。用临时文件和隔离数据目录做保存、Git 和热更新验证，禁止用真实用户草稿或正式运行实例故障注入。

### 11.2 分期工程任务（可直接作为开发 checklist）

依赖关系：M0 → M1 → [M2 + M3a + M4a] → M3b/M4b → M5 → M6 → M7。M3a 与 M4a 在 M1 公共 API 冻结后可与 M2 并行；M3b/M4b 需要 M2 CodeSurface。LSP 可在 M1 后并行实现 protocol/mock，但真实 host broker 与 UI 验收在 M5/M6。共享接口变更由集成负责人先合并合同及 fixtures，再各模块推进。M0–M7 全完成才可宣称 P0 重构完成。阶段内先对隔离新路径测试，再按兼容门槛启用；M7 最终生产切换后的回归不能用 M6 的开发验证代替。

| 任务 | 主要输出与动手位置 | 退出条件及证据 |
|---|---|---|
| M0-1 工程与原生兼容 | 独立 headless 小样与 GPUI demo，锁定 pulldown、Tree-sitter ABI 与核心语言 grammar/query、syntect fallback、RaTeX、Merman、resvg、Ropey、lsp-types 候选 feature；评估许可证/MSRV、arm64/现有发布架构离线构建、包体积 | 同一个现有 vendor GPUI，离线显示真实公式（混合基线）、全部 P0 Mermaid 图族最小 fixture（含中文）、多语言 token 与跨行样式；100k 行滚动和 JSON 保真最小原型；用 mock + 已安装的可信 Rust/Python LSP 初验位置协议和定义查询，输出候选版本、局限、测试记录。引擎缺陷须解决而非用近似渲染 |
| M0-2 基线与测试骨架 | 新增可重放 fixtures / benchmark harness / 失败注入策略；保留旧渲染器用于对照 | 第 12 节已知基线缺陷的 fixtures 可运行，包括真实源范围；涉及 GUI 的测试单列；性能保护初值记录，不擅自降需求 |
| M1-1 共享 document | 实现身份/scope、source/line index、edit map、rev、transaction、search、job key & capabilities，注册五 crate skeleton；确立 host store 合同 | UTF-8/UTF-16/UTF-32+CRLF+BOM roundtrip 测试；snapshot 不变性、dirty/undo、锁和身份不变量；无循环依赖；headless 可单独编译 |
| M1-2 共享任务/权限 | bounded tasks、cancellation、cache budget、host intent/event 与 fake host 测试 | 乱序结果、权限错误、跨 Worktree、跨 view、跨 generation 结果拒绝；save 完成回调只确认正确 revision |
| M2-1 代码 core | language registry、核心 grammar/query、高亮、fold/outline、injection、plain/syntect fallback、增量更新 | 第 4 节每个 P0 语言的实际 fixture，complete/partial/error 状态明确；incremental 与 full 一致；无独立 Markdown 高亮 |
| M2-2 原生 CodeSurface | GPUI 虚拟行、TextSystem、gutter、wrap/横滚、选择复制、查找、折叠、结构定位历史、大纲、显式源码编辑适配、主题/IME/undo | 单独 demo 与自动测试，跨行/折叠命中、中文/emoji、真实源 span、不同显示尺寸正确；阅读与编辑共享 session；没有一 token 一 Element、无全文同步解析 |
| M3a JSON core | strict tokenizer/CST、有序 members/occurrence、lexeme 保真、Pretty mapping、FormatProposal | 原始非空白 token 序列完全相等；错误不美化、幂等、深度/输出限制、重复键和超大整数精度 |
| M3b JSON GPUI | Raw/Pretty/Tree、节点 reveal、复制、错误位置、显式 Apply/另存/undo | 真窗口中双向定位、长数组分页；美化 preview 零磁盘写、应用为一次 rev transaction、stale proposal 拒绝 |
| M4a Markdown core | 递归 AST、事件栈、方言、完整源映射、TOC/anchors、脚注/引用、扩展注册、math/diagram prepare、资源诊断 | CommonMark/GFM conformance 与旧缺陷回归；数学/各图族真实语义、未知扩展原文可见；坏节点局部错误 |
| M4b Markdown GPUI | native Blocks/Paragraph 混合基线、virtual list/chunk、CodeSnippet + CodeSurface 嵌入、表格/图表/图片、搜索/选择/目录、Source/Preview/Split、IME/同步 | 原生实际窗口多公式/CJK、长代码/表格、跨块选区、精确锚定位、缩放/滚动/异步资源不跳动；全套 P0 界面和交互 |
| M5-1 宿主统一路由 | document_host、三类 ProjectDeck/FileWindow 入口、file bridge、共享 session、外部改动/atomic save/权限、Worktree/Agent location、settings/theme/keymap | 三 host 同一个 file 文档、独立 view 状态；Worktree 同名文件隔离；读写/冲突/关闭/恢复全路径；既有不在重构范围的预览和终端功能不退化 |
| M5-2 LSP | 唯一 protocol client，root/language fingerprints、trusted broker、position encoding/sync、definition、返回候选和导航记录 | mock server 多故障情形；核心 Rust、Python、C/C++、Go、JS/TS 真实配置跨文件定义例，有实际目标 span；无工具时可读且状态准确 |
| M6-1 热更新 | versioned shared snapshots、active/shadow/rollback、旧 DeckDraftSnapshot 兼容、进程回收/Generation 写锁 | 同版/restart/旧新/回滚真实隔离 Worker/App 测试，草稿字节及输入无损、保存不重复、Workbench/PTY 不中断；LSP 重建不能阻塞 first ready |
| M6-2 联合验收 | Markdown/代码/JSON 混合文件集、多个窗口、Agent 输出；统一 benchmark、完整安全/功能测试 | 第 12 节矩阵及 Release SLO；记录所有未达标，不能以 headless test 代替可见窗口 |
| M7 切换与退役 | production route 唯一新实现，删除旧 parser/近似图表/highlight/preview 缓存，处理状态迁移、依赖 + 全部回归 | 实际三个入口均使用新模块，rg/cargo tree 查证无旧生产调用/无第二个 GPUI；旧专属数据字段删/迁移有依据，并给出回滚所需兼容状态，全部阶段证据齐备 |

实现阶段在新旧并存时，仅允许同一文件**一条编辑和保存路径**；旧 renderer 可在开发 feature/隔离测试中 read-only 比较。不要让两个模式并行保存。新实现经过联合测试后再切换生产入口，后续删除旧模块；正式使用中不得保留近似公式/图表作为 fallback，错误路径应明确展示源文。暂不直接删除现有 Diff/CSV/HTML/媒体 preview 等独立功能，若未来迁移须另行测试。

### 11.3 Worktree 并行安排（可选）

一个 Agent 可以按 DAG 顺序执行全部任务；如多人协同，建议在 M1 API freeze 后划分：A=document/host/session/热交接，B=code core/registry/JSON core，C=code-gpui/JSON GPUI，D=Markdown core/engine/gpui，E=LSP broker/测试。集成者负责 common types、Cargo workspace/lock、GPUI version、公共 fixtures 和最终合并后的全部验收；不得分别自行更改协议格式或 workspace 依赖。M0/M1 共同评审后才并发，完成 shared contract 再集成；不要求实际调用多个 Agent。所有验证在最终候选 SHA 及统一 lock 上重跑，不以不同 Worktree 各自通过替代。

### 11.4 可验收的旧代码退出清单（2026-12-25 核验状态）

- [x] 独立 Markdown `.md`、代码 `.rs/.py/.c/.cpp/.go/.js/.jsx/.ts/.tsx/.html/.css/.toml/.yaml/.sh/Dockerfile` 等、JSON `.json` 从三种 host（`EmbeddedWorkspace` / `PersistentFilesWindow` / `StandaloneFilePreview`）均使用统一 `DocumentWorkbench` + `DocumentSessionStore`，Source/Preview/Split/Read/Edit/Raw/Pretty/Tree 单路径。
- [x] 原 `markdown_ast.rs`、`diagram_math.rs`、`code_highlight.rs` 已物理删除且 `rg` 验证零生产调用；旧 `pixel_x_to_char_col` / `extract_code_selection_text` 已移除；`snaildock-ui` 中旧 `DraftLockTable` 多窗写阻塞与 `deck_editor::save_markdown` 兜底写路径已退役（统一收敛至 `DocumentSessionStore` + `file_bridge::save_session_atomic`；`snaildock-runtime` 内已有兼容结构与测试保持完整不破环）。
- [x] `deck_view` / `drawers` 仅作为业务容器和宿主路由，文件树、全局 `TextInput`、媒体/CSV/HTML/Diff 预览、终端（10/10）、Worktree/编排（31/31）、鼠标与快捷键回归全部通过。
- [x] 旧视图模式、草稿、工作区状态可恢复；`SECTION_DOCUMENT_WORKBENCH_V2` 与旧版 `SECTION_DECK_DRAFTS` 双写兼容，按 `window_id` 严格多窗隔离，已确认保存操作 ID 与磁盘基线冲突校验完整，`seamless_slo_e2e` 15/15 通过。
- [x] 零本地 JS/Node/WebView 参与代码/Markdown/数学/图表预览，零新增常驻 daemon；`cargo tree --locked -i gpui` 确认为唯一 `vendor/gpui v0.2.2`，`snaildock-document` / `snaildock-code` / `snaildock-markdown` 对 `gpui` 依赖数为 0；LSP 仅在 `TrustScope::Trusted` 下按需启动。
- [x] 依赖图、Workspace 清理（已移除未使用 `bitflags` / `tiny_http` / `parking_lot` / `regex` / `unicode-width` / `unicode-segmentation` 冗余声明并统一 `ttf-parser` 与 `resvg` Workspace 声明）、全量自动测试已复验；版本号与发布配置未擅自修改。

#### 实际锁定依赖与许可证清单（`Cargo.lock` 2026-12-25）

| Crate | 锁定版本 | SPDX 许可证 | 用途 |
|---|---|---|---|
| `ropey` | `1.6.1` | `MIT` | 逻辑源码 Rope 与行列索引 |
| `similar` | `2.7.0` | `Apache-2.0` | 差异比较模型 |
| `tree-sitter` | `0.25.10` | `MIT` | 容错 CST、增量解析与查询引擎 |
| `tree-sitter-rust` / `python` / `javascript` / `typescript` / `go` / `c` / `cpp` / `json` / `yaml` / `toml-ng` / `bash` / `html` / `css` | `0.24.2` / `0.25.0` / `0.25.0` / `0.23.2` / `0.25.0` / `0.24.2` / `0.23.4` / `0.24.8` / `0.7.2` / `0.7.0` / `0.25.1` / `0.23.2` / `0.25.0` | `MIT` | 13 个内置原生 Tree-sitter 语法包（Dockerfile 使用原生扫描器，Makefile 等走 syntect 兜底） |
| `pulldown-cmark` | `0.13.6` | `MIT` | CommonMark + GFM 事件流与源码字节偏移解析 |
| `ratex-parser` / `ratex-layout` / `ratex-svg` / `ratex-font` | `0.1.16` | `MIT` | 原生纯 Rust LaTeX 数学解析、排版与 SVG 生成 |
| `merman` | `0.13.1` | `MIT OR Apache-2.0` | 原生纯 Rust Mermaid 解析、布局与 SVG 生成（覆盖全部 6 个 P0 图族） |
| `resvg` | `0.45.1` | `Apache-2.0 OR MIT` | 受限被动 SVG 栅格化与系统字体加载（过滤 LastResort，支持 CJK/Emoji） |
| `ttf-parser` | `0.25.1` | `MIT OR Apache-2.0` | 字体字形覆盖探测 |
| `lsp-types` | `0.97.0` | `MIT` | LSP 3.17 协议类型定义 |
| `url` / `percent-encoding` | `2.5.9` / `2.3.2` | `MIT OR Apache-2.0` | 严格 URL/路径解析与编码 |
| `regex` / `unicode-width` / `sha2` / `thiserror` | `1.13.2` / `0.2.3` / `0.10.9` / `2.0.21` | `MIT OR Apache-2.0` | 有界正则搜索、列宽估算、内容摘要与错误定义 |

## 12. 测试、性能 SLO 与最终交付标准

### 12.1 统一功能测试和属性测试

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

### 12.2 Markdown 语义、引擎及实际宿主专项

- **Core 语义测试**：固定 [CommonMark spec tests](https://spec.commonmark.org/)、[GFM spec](https://github.github.com/gfm/) 与项目黄金 fixtures；利用参考 AST 或预期语义而非在 GUI 运行 HTML 对照。检查 raw bytes、每节点 span 有效、树父子顺序、显示/源映射、重复 headings、多重样式、表格对齐、列表续段、嵌套引用、跨块 footnote 和链接。Unsupported 不允许吞内容。随机截断、Unicode、深递归、危险资源 fuzz/property tests。
- **Math/Diagram 语义与几何测试**：行内公式 ascent/descent、分数、矩阵、aligned、错误命令；公式以字体及 baseline 指标、源文精准复制、Retina 图像 golden 为验收。Mermaid 确认节点、边、标签、样式方向和孤立节点语义正确；加入图片对比但不以“截图看起来像”代替语义测试；没有真正覆盖图族不得声称支持。
- **Layout/Interaction 测试**：多字体/CJK/emoji/RTL，跨块拖选、键盘选取、折叠、极窄窗口、视口 resize、跨显示器、高 DPI、延迟图片加载、带公式段落换行、宽表/宽代码独立滚动、搜索与源文跳转。
- **调度/缓存测试**：文件 A 切 B 后 A 结果迟到；同文档快速输入中只展示正确 revision；改变主题和字号不重解析；引擎升级使 artifact 缓存失效；删除/修改本地图片失效；越界尺寸及缓存压力；关闭文档释放订阅与可回收资源。
- **真实宿主测试**：嵌入工作区、独立文件窗跟随/锁定、单文件预览；同路径多个窗口、同相对路径多个 Worktree、外部改动/删除/移动/只读/权限错误、保存失败原文件不变、冲突草稿不丢；Agent/终端连续输出时仍能交互。切换期间非 Active 无副作用、草稿与滚动恢复，热更新故障注入和回滚。另用真实 macOS GPUI 窗口测时序，不能仅靠 headless。
- **安全与鲁棒测试**：禁止外部路径/SSRF 重定向与 DNS 解析地址绕过、主动内容、复杂宏、巨大或损坏 SVG、恶意文件和病态输入；不自动执行、不静默联网；失败块回退后其余文档可阅读。

### 12.3 当前基线已验证的回归输入

以下结果来自重构前的旧版解析逻辑提取至临时独立程序，使用 pulldown-cmark 0.13（图片尺寸为桩；非真实 GPUI 窗口）。按右列作为新实现期望，每一项加入 headless 语义测试及必要的真实效果验收。

| 输入 | 现有实际结果 | 重构目标 |
|---|---|---|
| 行内 `$E=mc^2$` | 普通文本 E=mc^2 | 保留数学节点及原始范围，正确排版 |
| `\frac{1}{2}` | (1) / (2) | 二维分数 |
| 矩阵环境 | 原 LaTeX 命令 | 正确矩阵或明确诊断 |
| `flowchart LR; A --> B --> C`（实际两行） | 一条边，第二节点 ID 为 B --> C | 三节点、两边、LR 布局 |
| `sequenceDiagram; A->>B: request; B-->>A: reply`（实际三行） | 出现额外节点 B- | 两参与者，方向/虚线正确 |
| `flowchart TD; A --> B; C[isolated]`（实际三行） | 解析 C，渲染仅遍历边 | 显示独立节点 C |
| 嵌套引用 outer、inner、after | 丢失 outer | 内容完整、层级正确 |
| 外层有序项 1 → 子列表 → 原项续段 → 第 2 项 | 续段编号 2，末项变 3 | 续段仍属第 1 项，末项编号 2 |
| 两个空格后换行 | 合并成空格 | 保留硬换行 |
| HTML details 块 | 空文档块列表 | 安全的文字/源文回退或受限支持 |
| 120 行 fenced code | 头部及三段均映射为第 3–124 行 | 各 Chunk 具有真实源行范围 |

额外可直接执行 fixtures：

~~~text
> outer
> > inner
> after

1. one
   - inner

   after
2. two
~~~

另测表格列对齐、硬换行（两个空格接 LF）、大于 24 条 Mermaid 边与独立节点、LR/TD 实际布局、矩阵/上下标/分数 baseline。对 120 行围栏代码生成多个子行或 chunk，各 chunk 真实范围，源码第 90 行必须定位正确行而不是围栏头。旧查找仅计数、nowrap 裁切、跨块选择缺失等真实窗口问题都须由新交互测试捕获。

### 12.4 联合作业性能目标与 Release 实测数据（2026-12-25）

#### 实测环境与 Release Headless 基准结果

- **实测环境**：Apple M4 Max / 64 GiB RAM / macOS 27.3 (Build 26C62) / `rustc 1.96.0 (ac68faa20 2026-05-25)` / `--release --locked`
- **复现命令**：`cargo test --release --locked -p snaildock-markdown perf_benchmark_doc05_12_1 -- --ignored --nocapture`

| 基准项 | 样本量 | 实测 p50 | 实测 p95 | 实测 max | 对应起始目标 | 状态 |
|---|---:|---:|---:|---:|---|---|
| `code_100kib_treesitter_parse`（100 KiB Rust 全量解析+高亮+折叠+符号） | 7 | 22.37 ms | 103.31 ms | 103.31 ms | ≤ 350 ms | PASS（首轮冷初始化含在 max） |
| `code_1mib_treesitter_parse`（1 MiB Rust 全量解析） | 5 | 221.95 ms | 222.22 ms | 222.22 ms | ≤ 500 ms | PASS |
| `json_1mib_strict_parse_and_pretty`（1 MiB 严格无损解析+Pretty，原文件写入 0） | 5 | 13.97 ms | 14.94 ms | 14.94 ms | ≤ 1000 ms | PASS |
| `markdown_100kib_ast_and_index`（100 KiB 复杂 Markdown AST+索引） | 7 | 3.53 ms | 3.83 ms | 3.83 ms | ≤ 150 ms | PASS |
| `markdown_1mib_ast_and_index`（1 MiB 复杂 Markdown AST+索引） | 5 | 36.57 ms | 37.92 ms | 37.92 ms | ≤ 1000 ms | PASS |
| `ratex_complex_math_svg_and_raster`（对齐环境+积分+矩阵 SVG+Retina 栅格化） | 7 | 0.75 ms | 17.92 ms | 17.92 ms | 首次清晰可用，缓存命中免重算 | PASS |
| `merman_100node_flowchart_svg_and_raster`（100 节点中文流程图 SVG+栅格化） | 5 | 122.56 ms | 128.44 ms | 128.44 ms | ≤ 1000 ms | PASS |

> **未覆盖性能指标如实说明**：上述数据覆盖 CPU 核心管线（解析/高亮/折叠/符号/无损 JSON/AST/RaTeX/Merman/resvg）的 Release 实测；真机交互态 60/120 Hz Metal 呈现帧耗时（`100k` 行滚动 GPU 掉帧、键入/光标首帧像素延迟、多窗峰值 RSS）需在用户桌面实机会话下使用 Instruments / 真实交互窗口进一步采样，未以 headless CPU 指标冒充 GPU 呈现帧率。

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
| 首次打开 100 KB 纯文档首个可读画面 | p95 ≤150ms；500 KB ≤500ms；1 MiB ≤1s（复杂图占位，不等待全图） |
| Split 编辑后的正文预览更新 | p95 ≤250ms（含防抖，100 KB 典型文档；重图后台逐块到达） |
| 100–200 节点典型 Mermaid 图首次完成 | 目标 ≤1s，慢图可取消/重试，旧画面继续可用 |
| 已缓存公式/图表同条件重绘 | 不重新解析/布局；缩放时尽快复用旧产物，最终按需要清晰重绘 |
| 可用性 | offline 与正常连接下基本功能一致；不支持节点的源码与诊断完整 |

超时或超预算是功能状态而不是隐藏故障；显示 partial（含范围）并能读原文。不应以降低准确性、截断文档、吞掉代码/错误或禁用终端功能来达到性能指标。实际测量若无法达到，记录瓶颈和调整依据。

性能语料分为 10 KB、100 KB、500 KB、1 MiB Markdown，以及 100 KiB/1 MiB/100k 行代码、minified JSON、多公式/多图/宽表/复杂代码混排；再测 4 窗、多 Agent 持续输出、重图与大 JSON 同时、热切换。记录固定换行、字体、设备/显示 scale、构建 profile、冷/热缓存、p50/p95/p99、最长主线程阻塞、峰值 RSS/GPU、实际节点数量及后台任务数量。在 M0 确定测试流程与目标，M6 用相同方法复测。与本文数值不同必须给出实测和理由，不得虚报达标。

### 12.5 验收命令、隔离条件与证据

下面是新增 crate 后的最低检查列表，精确现有测试名称先从 workspace 获取，若 feature/profile 需要补充则记录等价实际命令；当前新 crate 尚未建立，不代表这些命令已运行。

~~~bash
cargo fmt --all -- --check
cargo metadata --locked --format-version 1
cargo check --workspace --locked
cargo test --locked -p snaildock-document
cargo test --locked -p snaildock-code
cargo test --locked -p snaildock-code-gpui
cargo test --locked -p snaildock-markdown
cargo test --locked -p snaildock-markdown-gpui
cargo test --locked -p snaildock-ui
cargo build --locked -p snaildock-cored -p snaildock-muxd -p snaildock-ui-worker
cargo test --locked -p snaildock-shell --test seamless_slo_e2e -- --test-threads=1
cargo test --workspace --locked
cargo tree --locked -i gpui
~~~

改动 crate 不新增编译警告，按项目工程纪律运行 RUSTFLAGS="-D warnings" 的检查（原有依赖警告如存在如实登记，不以禁 lint 规避）。实际 macOS 测试用同一提交的 Shell/Worker/cored/muxd 辅助程序、独立 App/data-dir/socket/PTY session、真实渲染路径（非截屏替代界面）。当前用户正式应用不参与破坏性测试。LSP 测试区分 mock 与真实 server：记录执行工具版本、fixture workspace 配置、预期定义及实际跳转；不可用说明阻塞，不能用词匹配冒充已验证。

最终交付给需求方：实现变更（文件级 diff 与 commit/SHA），依赖及 license/ABI 列表，支持语言/图族/方言能力矩阵，P0/P1/P2 状态，自动测试日志与真实 macOS 操作记录、回归截图/geometry/语义断言、基准数据、已知限制、迁移及回滚验证、旧模块退出清单。按以下格式给每项证据：任务 ID | 实现路径 | 命令或实际操作 | 预期 | 实际 | 通过/失败/未验证 | 后续阻塞。

#### 2026-12-25 实际验收命令执行记录

| 命令 | 退出码 | 实测结果摘要 |
|---|---:|---|
| `cargo fmt -p snaildock-document -p snaildock-code -p snaildock-code-gpui -p snaildock-markdown -p snaildock-markdown-gpui -- --check` | 0 | 5 个原生文档工作台 crate 全部符合 `rustfmt`（全仓历史未改动文件保留原样，未制造无关格式化 diff） |
| `cargo metadata --locked --format-version 1 > /dev/null` | 0 | 19 成员 Workspace 元数据与 `Cargo.lock` 一致 |
| `RUSTFLAGS="-D warnings" cargo check --workspace --locked` | 0 | 全仓 19 crate 零编译警告通过 |
| `RUSTFLAGS="-D warnings" cargo test --locked -p snaildock-document -p snaildock-code -p snaildock-code-gpui -p snaildock-markdown -p snaildock-markdown-gpui -p snaildock-ui` | 0 | 6 + 6 + 4 + 7 + 4 + 48 = **75 passed / 0 failed**（含真实跨文件 `rust-analyzer 1.96.0` 与 `Apple clangd 21.0.0` `SemanticLsp` 实测、无硬编码十六进制色值门禁、SSRF/SVG/路径穿越防护） |
| `cargo build --locked -p snaildock-cored -p snaildock-muxd -p snaildock-ui-worker` | 0 | 3 个核心后台/渲染二进制完整编译通过 |
| `cargo test --locked -p snaildock-shell --test seamless_slo_e2e -- --test-threads=1` | 0 | **15 passed / 0 failed**（含真实 GPUI Worker 渲染至 `IOSurface`、跨进程 Mach Port 翻页、三层热更新、25 轮压测、故障注入与 `SECTION_DOCUMENT_WORKBENCH_V2` 交接） |
| 全仓其余 crate 回归（`adapters` 7、`cored_e2e` 2、`domain` 10、`hook` 3、`muxd` 8、`platform` 13、`runtime` 31、`shell` lib 1、`storage` 4、`sys` 8、`snaildock-terminal` 10） | 0 | 全仓累计 **187 passed / 0 failed**（+ 1 个 `#[ignore]` Release 基准单独运行通过）；注：并行执行 `seamless_slo_e2e` 15 个并发子进程测试时会因 CPU 争抢触发单次 52ms vs 50ms 回滚抖动，串行 `--test-threads=1` 稳定通过 |
| `cargo tree --locked -i gpui` & 核心库反向检查 | 0 | 全仓唯一 `gpui v0.2.2 (/vendor/gpui)`；`snaildock-document`/`snaildock-code`/`snaildock-markdown` 零 `gpui` 依赖 |
| `cargo test --release --locked -p snaildock-markdown perf_benchmark_doc05_12_1 -- --ignored --nocapture` | 0 | 7 项 Release 核心基准全部优于起始目标（见 §12.4） |

#### 已知阻塞与未自动化验收缺口（如实登记）

| 项 | 状态 | 原因与复现说明 |
|---|---|---|
| Python / Go / TypeScript 真实外部 LSP 跨文件跳转 | **BLOCKED** | 当前宿主机未安装 `basedpyright-langserver`/`pyright-langserver`、`gopls`、`typescript-language-server`；代码内已实现完整命令发现与 `LspBroker` 路由，`rust-analyzer 1.96.0` 与 `Apple clangd 21.0.0` 真实跨文件定义跳转均已实测 `PASS` |
| 真机桌面交互目视与 60/120 Hz Metal 呈现帧率 | **待人工实机验收** | 自动化 E2E 已验证真实 GPUI Worker 渲染至 `IOSurface` 离屏帧及全部无头/宿主状态机，但人工在真机窗口中对 Light/Dark 配色观感、中文 IME 候选取词框位置、极窄分栏拖拽与 Instruments 呈现帧率的目视确认需用户实机复核 |

- [x] Markdown P0 语法、公式/图表、原生排版逻辑及 Source/Preview/Split 自动化验收通过，未知/错误节点显式回退原文且不吞内容。
- [x] Code P0 核心语言高亮、折叠、结构/位置导航、大文件保护与 `rust-analyzer` / `clangd` 真实跨文件 LSP 跳转通过（Python/Go/TS 外部 LSP 工具本机缺失，已标 `BLOCKED`）。
- [x] JSON Raw/Pretty/Tree、合法性校验、严格无损格式化、单事务撤销、预算门禁与另存保护全部通过；重复键/大整数/`-0`/转义保真。
- [x] 单一文档真源、单一写路径、单一共享语言/代码 surface，五库依赖无循环，三 host 统一路由，零 WebView/近似公式与假图，唯一 `vendor/gpui`。
- [x] Worktree、多窗共享与隔离、外部变动/删除/替换冲突、硬链接警告、权限、终端/Agent 和三层热更新自动化回归全部通过；旧生产路径移除且其它预览无回退。
- [ ] 全环境全覆盖收口（含本机补装 `basedpyright`/`gopls`/`typescript-language-server` 后的 3 语言真实 LSP 复测与真机桌面窗口人工目视/帧率验收）。


### 12.6 上游参考（依赖验证用，不是额外设计前置文档）

每阶段先跑相关 headless crate tests、GPUI 行映射/选择/导航场景测试和 macOS 实际窗口（Light/Dark、不同字体、IME、全屏、三 host、Worktree、热更新），再按项目规范统一 cargo fmt/check/test --workspace、锁定 deps/license 和使用说明。不得只以 Rust 测试通过宣称真实 UI 已验证；语义集成测试依赖哪些可选工具逐个记录。在新路径没有覆盖原有保存、恢复、文件链接之前不删除旧生产路径。

上游技术参考（用于 M0 选型，非已经安装或验证所有语言）：
- Tree-sitter [基础解析与坐标](https://tree-sitter.github.io/tree-sitter/using-parsers/2-basic-parsing.html)、[高亮及注入](https://tree-sitter.github.io/tree-sitter/3-syntax-highlighting.html)、[tags 导航](https://tree-sitter.github.io/tree-sitter/4-code-navigation.html)、[Rust Parser API](https://docs.rs/tree-sitter/latest/tree_sitter/struct.Parser.html)。
- Syntect [ParseState](https://docs.rs/syntect/latest/syntect/parsing/struct.ParseState.html) 用于跨行状态和检查点后备方案。
- Microsoft [LSP 3.17 规范](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/)，实际工具按各自官方安装和项目配置管理。
- IETF [JSON RFC 8259](https://www.rfc-editor.org/rfc/rfc8259.html)、[JSON Pointer RFC 6901](https://www.rfc-editor.org/rfc/rfc6901.html)；[serde_json](https://docs.rs/serde_json/latest/serde_json/) Value 结构是普通 JSON 数据模型，不是本设计的无损格式化 AST。
- 当前项目 vendor/gpui/src/elements/{uniform_list,list}.rs、vendor/gpui/src/text_system.rs 提供首期原生组件与 shaping 接口。本文内已包含 Markdown 目标规范及回归输入。
- [CommonMark spec tests](https://spec.commonmark.org/)、[GFM](https://github.github.com/gfm/)、[pulldown-cmark 0.13 Options](https://docs.rs/pulldown-cmark/0.13.6/pulldown_cmark/struct.Options.html)、[RaTeX](https://github.com/erweixin/RaTeX)、[ratex-svg](https://docs.rs/ratex-svg/latest/ratex_svg/)、[Merman](https://github.com/Latias94/merman)、[resvg/usvg](https://github.com/linebender/resvg)。

## 13. 后续扩展及最终边界（不影响本轮 P0）

按研发日常使用价值排序，而不是继续堆功能：

1. **Agent 与文件定位闭环**：终端/Agent 生成的文件:行号直接打开所属 Worktree，预览后复制精确范围回 Agent；检测文件更新并保留当前阅读位置。这是 SnailDock 相比单独 Markdown viewer 或编辑器最有价值的连接。
2. **变更阅读**：在文件树显示 Git 状态、代码 gutter 显示行级新增/删除/修改，点击在原生 Diff 展开上下文，支持查看当前 Worktree 相对于目标提交的变化。不要把“代码已打开”误当“改动已审阅”。
3. **统一文档导航**：统一的打开文件/跳转/查找/历史路径，不因 Markdown、JSON、代码、Diff 类型不同而失去选择、快捷键和位置。跨窗口可以独立 pin；工作区自动跟随与手动锁定模式明确。
4. **结构化数据优先扩展**：CSV/TSV 的虚拟网格和类型/列宽、日志按行过滤跟随与冻结、PDF 原生预览、图片高分辨率缩放；Notebook 先静态查看。所有都遵循 document host、read-only、异步任务与权限。不要因 HTML 文件而引入 WebView 技术栈到整个预览模块；HTML 源码由 code surface 展示。
5. **谨慎扩展编辑器**：先确保选择、复制、查找、折叠、跳转、JSON、改动对比和稳定保存；IDE 级重构、debugger、build、终端命令生成、包管理等继续交给现有 Agent/终端或用户 IDE。可通过打开外部编辑器的显式 host action 协作，而不是无边界重造。

最终应形成：以 SnailDock 为研发工作台，Markdown 负责技术语义和图文呈现，Code Reader 负责真实源代码与数据阅读，Git/Diff 负责审阅，Agent/终端负责执行；它们共享同一文件身份、文档数据和导航体系。基础路径不依赖 LSP，而可信语言服务把“看代码”升级为“顺着真实定义读整个项目”。只有在正确性、性能和无损交接经过实测后，才删除旧预览实现。
