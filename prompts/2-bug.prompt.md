审计了当前提交 `5ec8b50`，发现 **10 个有明确触发条件的问题**，其中 5 个为 P2，5 个为 P3。

## P2 · 功能失效或操作中断

| 问题 | 触发条件与影响 |
|---|---|
| **1. 头显自动维护会漏掉重试** | 首次写入失败，或服务启动时仍处于 5 秒冷却期，只要随后没有新的 `iw event`，守护脚本就会一直阻塞等事件。冷却结束也不会再次检查，服务仍在运行，区域却可能一直未恢复。[frame-regdom-watch.sh](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh:88) |
| **2. 头显服务更新中断后，重试可能误报成功** | 新脚本和 unit 已替换到磁盘，但更新在重启服务之前中断。再次执行时，探测只检查磁盘哈希和服务是否运行，仍在执行旧脚本的进程也会通过检查。界面可能报告自动维护已就绪。[frame.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:711) |
| **3. Windows 服务更新失败可能让原本可用的自动应用消失** | 更新先卸载旧服务、清理文件，再立即重装。如果界面轮询或其他管理工具仍持有服务句柄，Windows 会延迟删除服务记录，同名重装可能失败。句柄释放后旧服务也会被删除。[service.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:349) · [Microsoft `DeleteService` 文档](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-deleteservice) |
| **4. 一台适配器明确失败会跳过后续适配器** | 连接两台适配器时，排在前面的设备如果在枚举后被拔掉，即使确认尚未向它提交设置，服务也会直接结束整批处理。仍连接的设备要等下一次触发才有机会恢复。[service.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:896) |
| **5. 正常关闭窗口会打断进行中的修改** | 点击标题栏关闭按钮会直接移除窗口。退出路径只等待日志线程，服务安装、更新和头显设置都没有纳入关闭流程。例如，更新服务期间退出，可能停在旧服务已卸载、新服务尚未安装的阶段，界面也收不到最终结果。[gpui_main_view.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:330) · [退出清理](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:461) |

## P3 · 状态误导、操作丢失和资源开销

| 问题 | 触发条件与影响 |
|---|---|
| **6. 已禁用的 Windows 服务仍显示「已开启」** | 服务已注册但被禁用时，例如卸载停在「已禁用、尚未停止」阶段，界面仅凭 `installed` 显示「已开启」。代码算出了「已安装但未启用」的详情，但在该状态下没有渲染出来。[gpui_main_view.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:299) |
| **7. 在设备刷新期间确认服务操作，操作会被静默丢弃** | 设备枚举期间，自动应用按钮仍可点击。用户确认后，对话框先关闭，后台入口随后因为已有任务而直接返回。安装、卸载、清理和更新都可能出现点了确认却没有执行的情况。[gpui_main_view.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:70) · [gpui_state.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs:192) |
| **8. `--demo` 经 UAC 提权后变成正式模式** | 从未提权的终端运行 `--demo` 并同意 UAC 时，启动参数没有传给新进程。打开的窗口会查询真实设备，后续设置按钮也会作用于真实系统。[gpui_entry.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_entry.rs:70) · [Microsoft `ShellExecuteW` 文档](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shellexecutew#parameters) |
| **9. 日志导出失败可能毁掉已有导出文件** | 用户选择覆盖旧文件后，程序先截断目标，再读取和写入日志。遇到磁盘写满或读取源日志失败时，虽然会报告失败，已有文件却可能只剩部分内容。[gpui_state.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs:375) · [gpui_frame_view.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_frame_view.rs:98) |
| **10. 空闲界面仍反复重建整块日志文本** | 主窗口每 180 毫秒无条件请求重绘。本机设置页每次重绘都会遍历可见日志并重新拼接完整文本，即使日志没有变化。日志越多，窗口闲置时重复的格式化和分配越多。[重绘循环](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:26) · [日志渲染](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:204) |

**验证范围**。Bash 语法检查通过，前两项已用模拟命令复现。其余问题依据当前源码与相关 API 行为确认，尚未在 Windows 或 Steam Frame 真机上验证，也未做长时间压力测试。本次为只读审计。

::code-comment{title="[P2] 头显自动维护会漏掉重试" body="在仍需修复时为下一次合规重试保留唤醒时间，使冷却和次数限制到期后的检查不依赖新的无线事件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=88 end=105 priority=2}
::code-comment{title="[P2] 头显服务更新中断后可能误报就绪" body="将已应用版本的确认放到服务重启和复查成功之后，重试可以补完磁盘文件已经更新的安装。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=711 end=715 priority=2}
::code-comment{title="[P2] Windows 服务重装忽略 SCM 延迟删除" body="更新中的同名服务重建需要处理删除待完成状态。其他进程持有服务句柄时，DeleteService 返回成功只代表已标记删除。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=361 end=362 priority=2}
::code-comment{title="[P2] 单台适配器明确失败会中止整批" body="把确定未写入的单设备失败汇总到批次结果，并继续处理其他适配器。提交结果不确定时仍应保留暂停保护。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=908 end=916 priority=2}
::code-comment{title="[P2] 关闭窗口未协调进行中的修改" body="让标题栏关闭和系统关闭使用同一套流程。在允许退出前，让修改任务完成或到达可安全中断的位置。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=329 end=330 priority=2}
::code-comment{title="[P3] 已禁用服务仍显示为已开启" body="根据 enabled 渲染已安装服务的启用状态，并在禁用时显示对应详情。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=299 end=306 priority=3}
::code-comment{title="[P3] 忙碌时确认服务操作被静默丢弃" body="仅在操作被接受后关闭确认框，或者在设备任务占用工作通道时禁用确认并给出状态反馈。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=70 end=81 priority=3}
::code-comment{title="[P3] UAC 提权时丢失演示参数" body="提权启动需要保留已验证的启动模式，保证演示请求不会落入正式模式。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_entry.rs" start=70 end=76 priority=3}
::code-comment{title="[P3] 导出失败会破坏已有日志文件" body="先写入目标目录中的临时文件，等导出和刷新成功后再替换目标。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs" start=375 end=380 priority=3}
::code-comment{title="[P3] 空闲轮询仍触发完整日志重绘" body="将界面通知限制为状态变化和正在播放的动画，避免空闲时重新格式化和拼接日志。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=38 end=42 priority=3}