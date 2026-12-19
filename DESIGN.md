# DESIGN.md — Packet Sniffer 设计规范

本文件是 UI 层唯一权威的设计 token 与组件规范来源。代码里的 token 定义在
`crates/desktop-ui/src/theme.rs`，控件实现在 `crates/desktop-ui/src/ui/`。改 UI 时先对照本文件，
不要在各页面写死色值、圆角或高度。

## 设计原则

- 对标 Proxyman 的抓包工作台：左「来源」列表 + 中「请求表格」+ 底「请求/响应检查器」三栏骨架。
- 原生组件（NSH，无 JS 运行时），密度紧凑，信息优先。
- 所有颜色都是 `AdaptiveColor`（浅/深双色），深浅色切换由平台原生完成，**不触发重绘**。
- 强调色固定为 Proxyman 橙 `#f5822f`；`Replay` 语义用蓝、`Intercept` 语义用橙。

## 颜色 token（`theme::colors`）

| Token | 浅色 | 深色 | 用途 |
| --- | --- | --- | --- |
| `WINDOW` | `#ffffff` | `#1b1b1b` | 窗口底色 |
| `CHROME` | `#fbfbfd` | `#1e1e1e` | 工具栏 / 检查器底板 |
| `SIDEBAR` | `#fbf9f7` | `#1b1b1b` | 侧边栏（浅色略暖） |
| `SURFACE` | `#ffffff` | `#1e1e1e` | 表格与内容区 |
| `RAISED` | `#f5f5f5` | `#2d2d2d` | 表头 / 分区标题 / 悬停底 |
| `ALT` | `#f5f5f5` | `#292929` | 隔行底色 |
| `BORDER` | `#e3e3e3` | `#424242` | 分隔线 |
| `LINE` | `#ededed` | `#323232` | 更淡的内部分隔线 |
| `TEXT` | `#262626` | `#dcdcdc` | 正文 |
| `MUTED` | `#818181` | `#9a9a9a` | 次要文字 |
| `FAINT` | `#9a9a9a` | `#6e6e6e` | 列标题、序号等最弱文字 |
| `ACCENT` | `#f5822f` | `#f5822f` | Proxyman 橙强调 |
| `SELECTION` | `#ca712b` | `#bb6625` | 选中行 / 选中侧边栏 |
| `ON_ACCENT` | `#ffffff` | `#ffffff` | 选中行上的文字 |
| `ACCENT_SOFT` | `#f5822f` @14% | `#f5822f` @18% | 筛选标签、状态胶囊浅底 |
| `BLUE` | `#0a66c2` | `#3b9bff` | 主按钮 / 链接 / Replay |
| `GREEN` | `#22b24c` | `#32d74b` | 成功 / 运行中 / 开启 |
| `RED` | `#e5484d` | `#ff5f57` | 错误 / 失败 |
| `ORANGE` | `#e8912d` | `#ffa726` | Intercept / 暂停 |
| `PURPLE` | `#8e5bd9` | `#c084ff` | 高亮 |
| `TEAL` | `#2a9d8f` | `#40c8b0` | 高亮 |
| `GRAY` | `#8e8e93` | `#8e8e93` | 高亮 / 中性 |
| `WHITE` | `#ffffff` | `#ffffff` | 纯白 |

高亮标记色统一走 `theme::highlight_color(Highlight)`（红/橙/黄/绿/蓝/紫/灰），不要在页面里单独映射。

## 圆角（`theme::radius`）

| Token | 值 | 用途 |
| --- | --- | --- |
| `CONTROL` | `6.0` | 按钮、输入框、开关 |
| `CHIP` | `4.0` | 标签、chip |
| `PANEL` | `8.0` | 卡片、面板 |

## 尺寸与密度（`theme::size`）

| Token | 值 | 用途 |
| --- | --- | --- |
| `TOOLBAR_HEIGHT` | `48.0` | 顶部工具栏 |
| `TAB_HEIGHT` | `34.0` | 表格/检查器 tab 行 |
| `TABLE_HEADER` | `28.0` | 表格列头 |
| `ROW` | `26.0` | 表格数据行 |
| `SIDEBAR_WIDTH` | `248.0` | 左侧来源列表 |
| `INSPECTOR_HEADER` | `30.0` | 检查器页头 |
| `STATUS_BAR` | `30.0` | 底部状态条 |

页面级页头（设置页、编辑器）统一 **44px** 高。主/次/图标按钮统一 **28px** 高。

## 字体（`theme::SANS` / `theme::MONO`）

- `SANS`（无衬线，按平台）：macOS `Helvetica Neue`，Windows `Segoe UI`，其余 `sans-serif`。
- `MONO`（等宽，按平台）：macOS `SF Mono`，Windows `Consolas`，其余 `monospace`。
- 正文默认用系统无衬线；URL、方法、状态码、body、十六进制等**一律用 `MONO`**。
- 目前 `SANS` 尚未被显式引用（正文走 NSH 默认字体）；新增无衬线显式排版时用 `theme::SANS`，不要写死字体名。

## 语义色映射

| 语义 | 颜色 | 说明 |
| --- | --- | --- |
| 重放（`origin = Replay`） | `BLUE` chip | 请求来源为重放 |
| 断点拦截（`origin = Intercept`） | `ORANGE` chip | 请求来源为断点改包 |
| 运行中 / 成功 | `GREEN` | 状态点、开关开启 |
| 暂停中 | 琥珀 `ORANGE` 暂停条（34px 高） | 顶部 `pause_bar` |
| 提示 / 通知 | `GREEN` banner | 顶部 `notice_banner` |
| 错误 | `RED` banner | 顶部 `error_banner` |

## 控件规范（`ui/widgets.rs`）

- `accent_button`：橙色主按钮，28px 高，圆角 `CONTROL`。
- `subtle_button`：次级按钮，28px 高。
- `icon_button`：图标按钮，28px 高。
- `plain_text` / `muted_text` / `mono`：正文 / 次要 / 等宽文字。
- `chip`：小标签，圆角 `CHIP`，语义色底。
- `status_dot`：状态点（配合 GREEN/RED/ORANGE）。
- `toggle`：开关 34×20，开启时 GREEN 状态点。
- `tab_button`：底部 2px `ACCENT` 下划线表示选中。
- `section_title`：可折叠分区标题（侧边栏/设置页）。
- `vertical_divider` / `horizontal_divider`：用 `BORDER`/`LINE`。

## 页面骨架

- **chrome**（顶部）：启动/停止圆钮、筛选/清空、断点开关+状态点、状态胶囊、排序、导出、`⋯` 菜单。
- **sidebar**（左 248px）：收藏 / 全部 / 工具 / 应用 / 域名分组 + 底部筛选框；分组用 `section_title` 可折叠。
- **table**（中）：`kind_tabs`（全部/HTTP/HTTPS/JSON/错误 + method pills）+ 9 列可排序表头 + `virtual_list` 虚拟滚动。
- **inspector**（底）：请求/响应各 5 个 tab，header 30px。
- **settings / editor / rules**：全页视图，页头 44px + `save and apply` 主按钮。

## 明暗主题

- 颜色一律从 `theme::colors` 取，禁止写死 `#hex`（除非是 `highlight_color` 的 `color_tone` 特殊映射）。
- 深浅切换不触发重绘，因此所有颜色必须以 `AdaptiveColor` 存在，不要按运行时分支手写两套。

## 维护约定

- 新增颜色/圆角/尺寸先加 token 再引用，PR 里贴对照表更新本文件。
- `TODOS.md` 的「补一份 DESIGN.md」完成于本文件；后续 UI 工作直接引用本文件。
