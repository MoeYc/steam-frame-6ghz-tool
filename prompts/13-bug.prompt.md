按 [审计提示](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/prompts/1-review.prompt.md) 审查了当前版本 `524e4fa`，发现 **3 个 P2、2 个 P3**。

## 问题一览

1. **[P2] Windows 自动应用启动失败时丢失具体原因。** 日志配置缺失、目录不可写或磁盘写满时，服务会在接触适配器前退出。启动入口把具体错误折叠成通用退出码，界面仍可能显示「已开启」，而本次服务日志没有创建。应保留初始化错误，并在界面显示启动失败。 [service.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:1185)

2. **[P2] 头显设置可能因回读太早而跳过安装自启服务。** Linux 会把区域设置请求排队处理。程序只回读一次，如果配置已写入、驱动仍在切换区域，就会提前结束，用户必须重新执行才能继续安装。可以在限定时间内复查状态，保持只提交一次设置请求。 [frame.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:914) · [Linux 内核源码](https://codebrowser.dev/linux/linux/net/wireless/reg.c.html#3255)

3. **[P2] 头显自启服务遇到一次写入额度登记失败后，可能一直不再修复。** 例如磁盘短暂写满时，失败分支会清除重试计划。磁盘恢复后，如果没有新的无线事件，定期检查即使发现区域仍不符，也只会记录告警。已用模拟故障复现。 [frame-regdom-watch.sh](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh:133)

4. **[P3] 受宿主 Job 限制时，取消操作可能留下 PowerShell 进程。** 在无法建立私有 Job 的回退路径上，取消只终止直接子进程。如果此时驱动辅助进程正在执行 CIM 查询，它启动的 PowerShell 可以继续运行。普通私有 Job 路径具备进程树回收能力。 [windows_process.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs:364) · [Microsoft 进程终止文档](https://learn.microsoft.com/en-us/windows/win32/procthread/terminating-a-process)

5. **[P3] GUI 日志首次打开失败后，存储恢复也不会重新写入。** 程序日志和头显操作日志都会缓存首次打开的结果。用户腾出磁盘空间或修复权限后，后续记录仍无法写入，直到重启程序。 [logs.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/logs.rs:638)

::code-comment{title="[P2] 保留服务初始化失败的原因" body="读取日志配置或创建日志会话失败时，应将具体错误写入仍可用的诊断渠道，并让界面区分已启用与启动失败。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1185 end=1192 priority=2}
::code-comment{title="[P2] 给头显区域回读留出时间" body="在单次设置请求后做有截止时间的只读复查，避免驱动尚未完成切换时退出并跳过自启安装。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=912 end=915 priority=2}
::code-comment{title="[P2] 为登记失败保留退避重试" body="暂时无法登记写入次数时应保留下一次检查时间。再次检查时仍须先成功登记，才能尝试写入。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=132 end=135 priority=2}
::code-comment{title="[P3] 回退路径只会回收直接子进程" body="为宿主 Job 限制嵌套时的取消场景验证 CIM 查询进程的退出。目前终止驱动辅助进程后，PowerShell 仍可留在宿主 Job 中。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs" start=364 end=369 priority=3}
::code-comment{title="[P3] 日志打开失败后无法自动恢复" body="对首次打开失败的日志会话做有间隔的重试，让存储恢复后的记录可以落盘。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/logs.rs" start=638 end=642 priority=3}

## 验证

Bash 和 Python 脚本语法检查通过，并模拟复现了第 3 项。Windows 目标检查因本地缺少 `gpui-kit` 且依赖下载代理无法连接而中止。Windows 和头显真机行为尚未验证。本次审计未改动仓库文件。