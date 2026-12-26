# GhostDesk (`ghost-desk`)

> **轻量、无痕、零注入的 Windows 桌面一体化中枢（Rust + 原生 Win32 / Shell COM / NVML / ETW）**
>
> A lightweight, zero-injection Windows desktop icon organizer, anti-sort layout lock guard, taskbar folder deduplicator, and compact 2-in-1 hardware HUD & sticky note — built in pure Rust (`~650 KB` standalone silent binary).

---

## 为什么做 GhostDesk？

传统的桌面整理与监控工具往往需要 Hook `explorer.exe`、在桌面画满半透明栅栏框、注入游戏 DLL 读帧率，或者加载有反作弊风险的老旧内核驱动（如 `WinRing0`）。

**GhostDesk** 坚持全链路原生官方 API：
* **零 DLL 注入 / 零 Explorer Hook / 零跨进程内存读写**：纯官方 `IShellWindows` / `IFolderView2` / `IShellView2` COM 接口。
* **反作弊友好**：FPS 监控走 Windows 官方 ETW（Intel PresentMon 同款原理），GPU 数据直接动态调用驱动自带 `nvml.dll`，绝不注入游戏进程、绝不附带黑名单内核驱动。
* **极致轻量与绿色便携**：无黑窗版 `ghost-desk-silent.exe` 仅约 **650 KB**，不写注册表，单目录即放即用，删除即卸载。

---

## 核心特性

### 1. 隐形分区自动摆放（Zero-Chrome Zoning）
* 不画任何多余边框，保持原汁原味的 Windows 壁纸桌面。
* 通过 [ghost-desk.toml](./ghost-desk.toml) 将屏幕工作区划分为隐形逻辑区域（系统图标 / 应用快捷方式 / 文件夹 / 文档媒体 / 游戏网页链接 / 兜底区），自动识别高 DPI（`PerMonitorV2`）、任务栏边界与系统网格间距（`IFolderView::GetSpacing`），零重叠对齐。

### 2. 防排序 / 防刷新锁死守护 + 完整支持单选/多选拖动
* 后台维护本地权威锁定布局表（`pinned_layout.json`）。
* **拦截误操作**：只要后台运行中，无论怎么右键点“排序方式”“刷新”或误开“自动排列图标”，都会在 **< 0.8 秒内自动拉回锁定位置**；只有退出后台或按 `Ctrl + Alt + G` 重置排序才会重新排布。
* **精准识别手动拖动**：结合桌面左键拖拽手势、Explorer 当前选中集（`SVGIO_SELECTION`）与刚性平移向量校验，**单选或框选多个图标拖动调整位置**均会被平滑接受并自动更新锁定坐标。

### 3. 专属“新文件出现区”（New-Files Landing Zone）
* 桌面新增/下载的文件自动落到 **屏幕正下方（`bottom-center`，可自定义）** 的专属区域并锁定。
* 只要你不手动拖走它，哪怕点右键排序或刷新，新文件都会稳稳留在新文件区；一旦你手动把单个或多个新文件拖到其他区域，自动解除“新文件”标记并记住新位置。

### 4. 任务栏同名文件夹唯一（Taskbar Folder Deduplicator）
* 通过 `IShellWindows` 实时监控资源管理器窗口：重复打开同名文件夹时，自动关闭多余的新窗口并把原窗口唤出置顶。
* 自动兼容 Windows 11 资源管理器多标签页（绝不误关包含多个标签页的窗口）。
* 默认 `same-path`：只有**完全相同路径**的文件夹才去重，不同目录下的同名文件夹（如 `D:\A\src` 与 `E:\B\src`）互不影响；也可改为 `same-name`（只按文件夹名去重）。

### 5. 监控 + 便签二合一紧凑玻璃面板
* **最上方紧凑监控条**：实时显示 **FPS**（零注入 `DXGI` / `D3D9` / `DxgKrnl` ETW）、**NVIDIA GPU**（原生 `nvml.dll` 直读占用、温度、显存、功耗）、**CPU 占用** 与 **内存占用**；按住监控条即可拖动整个面板。
* **下方无边框暗色便签**：Win11 原生圆角、无刺眼白色滚动条、支持滚轮平滑滚动与原生中文输入法、400ms 防抖自动保存至 `ghost-desk-note.txt`，右下角自由缩放，`Win + D` 不消失。
* **游戏 HUD 一键切换（`Ctrl + Alt + T`）**：
  * **桌面模式（`DESK`）**：完整监控 + 便签二合一卡片，安静沉底在普通窗口之下。
  * **游戏模式（`HUD`）**：自动收起下方便签，仅保留顶部极简监控条，切换为 **置顶 + 100% 鼠标穿透**。
* **安全 CPU 温度接入**：绝不使用易触发反作弊的 `WinRing0` 驱动，也不展示假 ACPI 静态温度；若后台同时开启 **HWiNFO64（启用 Shared Memory）** 或 **CoreTemp**，面板会自动零开销读取精准 CPU 封装温度。

### 6. 桌面文件夹指向区（Folder Portals）
* 在桌面上固定任意多个 **内嵌资源管理器视图**，每个永久指向一个具体文件夹：**只有地址栏，没有侧边栏、功能区、状态栏**。
* 基于官方 `IExplorerBrowser` 控件（与资源管理器同一套视图），原生支持双击打开、拖放进出、`F2` 重命名、`Delete`、`Ctrl+C / V / A`、右键菜单、列排序。
* 紧凑暗色顶栏：`后退` / `上一级` / `回到指向的文件夹` 三个按钮 + 可直接输入路径回车跳转的地址栏 + 指向区名称。
* 沉底在普通窗口之下、`Win + D` 不消失；拖动顶栏移动、拖动边缘调整大小，位置按名称自动记忆。
* **桌面图标自动让位**：指向区或监控面板放下/移动后，被盖住的桌面图标会自动挪到所属分区的空位并重新锁定。
* 修改 `ghost-desk.toml` 或使用 CLI 增删后 **后台自动热加载**，无需重启。

```powershell
ghost-desk portal add "D:\Downloads" --name 下载               # 默认详细信息视图
ghost-desk portal add "D:\Projects" --name 项目 --view icons     # details / icons / list / tiles / thumbnails
ghost-desk portal list
ghost-desk portal remove 下载
```

或直接写入配置：

```toml
[[portals]]
name = "下载"
path = 'D:\Downloads'
view = "details"
```

---

## 快速上手

### 方式一：直接下载便携版（推荐）
从 [Releases](https://github.com/lijian616c-coder/ghost-desk/releases) 下载压缩包解压到任意文件夹：
1. **首次初始化排版**（可选）：在目录中运行 `ghost-desk.exe arrange`（会自动先备份原桌面坐标到 `.ghost-desk-snapshots\last_backup.json`）。
2. **启动无痕守护**：右键 `ghost-desk-silent.exe` → **以管理员身份运行**（管理员权限用于开启 Windows 官方 ETW 实时 FPS；普通双击也可正常使用其余全部功能）。
3. **随时还原原桌面**：运行 `ghost-desk.exe restore`。

### 方式二：从源码编译（Windows / Rust MSVC）
```powershell
cargo build --release
```
产物位于 `target\release\ghost-desk-silent.exe`（无黑窗本体）与 `target\release\ghost-desk.exe`（命令行工具）。

---

## 快捷键一览（均可在 `ghost-desk.toml` 自定义或禁用）

| 快捷键 | 功能 |
| :--- | :--- |
| `Ctrl + Alt + G` | **重置排序**：按分区规则重排全部桌面图标并重新锁定 |
| `Ctrl + Alt + Z` | 撤销/恢复上一次备份快照并锁定 |
| `Ctrl + Alt + S` | 保存当前分辨率快照并锁定当前手动布局 |
| `Ctrl + Alt + N` / `Ctrl + Alt + M` | 显示 / 隐藏监控 + 便签二合一面板 |
| `Ctrl + Alt + T` | 切换：**桌面贴底二合一 (`DESK`)** ↔ **收起便签、置顶鼠标穿透游戏 HUD (`HUD`)** |
| `Ctrl + Alt + F` | 显示 / 隐藏全部文件夹指向区 |
| `Ctrl + Alt + Shift + Q` | 干净退出后台（解除图标锁死、保存便签、关闭面板、停止 ETW） |

---

## CLI 常用命令

```powershell
ghost-desk list                  # 只读查看分辨率、网格间距、图标坐标与标志位
ghost-desk init                  # 生成默认 ghost-desk.toml 配置文件
ghost-desk arrange --dry-run     # 预演隐形分区计划（不移动任何图标）
ghost-desk arrange               # 执行隐形分区排版并锁定（自动先保存备份）
ghost-desk snapshot [name]       # 保存命名或按当前分辨率命名的布局快照
ghost-desk restore [name]        # 恢复备份（默认 last_backup）
ghost-desk stats                 # 终端采样打印 GPU/CPU/RAM/ETW FPS 实时状态
ghost-desk portal add <路径>      # 新增桌面文件夹指向区（portal list / portal remove <名称>）
ghost-desk watch --verbose       # 前台带日志运行完整后台守护（便于调试）
```

---

## 模块架构

```text
src/
├── desktop.rs    # Shell COM 引擎 (IShellWindows / IFolderView2 / IShellView2 / SVGIO_SELECTION)
├── layout.rs     # 高 DPI 原生网格推算、隐形分区排版与专属新文件区布局算法
├── pinned.rs     # 权威锁定坐标持久化与漂移检测
├── dedup.rs      # IShellWindows 任务栏同名/同路径文件夹去重（兼容 Win11 多标签）
├── monitor.rs    # 动态 NVML GPU + Win32 CPU/RAM + HWiNFO/CoreTemp + 零注入 ETW DXGI/D3D9/DxgKrnl FPS
├── panel_ui.rs   # 原生 Win32/DWM 紧凑监控+便签二合一卡片与置顶穿透 HUD
├── portal_ui.rs  # IExplorerBrowser 桌面文件夹指向区（无侧边栏 + 地址栏 + 热加载）
├── watcher.rs    # 单实例守卫、防排序锁死、多选拖拽识别、目录监听与全局热键调度
├── snapshot.rs   # 多分辨率快照备份与恢复
└── config.rs     # TOML 配置定义与默认模板
```

## License

[MIT](./LICENSE)
