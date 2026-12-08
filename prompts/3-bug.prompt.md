审计了 `596efc1`（含）到 `8b3d9b1` 的 9 笔提交，发现 **8 个问题**。优先处理头显漏重试、Windows 服务更新后无法补启动、日志覆盖丢失，以及 `--demo` 提权后进入正式模式。

### P2

1. **头显首次读取监管区域失败后，可能一直不再检查。** 首次 `iw reg get` 失败或暂时读不到 `phy#0` 时，`retry_at` 仍为 0。即使两秒后读取已恢复，只要没有新事件，守护进程就会一直等。模拟验证了这个分支，也验证了写入失败分支会在 5 秒后重试。[frame-regdom-watch.sh](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh:59)
2. **Windows 服务副本换成功、首次启动失败后，界面没有重试入口。** 例如依赖服务暂时启动失败，程序会报错，但副本哈希已经一致，更新按钮随即消失。再次调用更新也会提前返回，已连接的适配器要等下一次触发或人工启动。[更新流程](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:397) · [StartServiceW 文档](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-startservicew)
3. **覆盖导出时，失败仍会破坏已有日志文件。** 本机和头显日志导出都会先截断目标，再读取和写入源日志。源文件被清理、读取失败或磁盘写满时，旧文件可能变成空文件或残缺文件。[本机日志](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs:377) · [头显日志](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_frame_view.rs:107)
4. **`--demo` 经 UAC 提权后仍会进入正式模式。** 从普通权限终端启动演示并同意 UAC 时，重启调用没有传递参数。此后窗口会查询真实设备，确认设置也会作用于真实系统。[gpui_entry.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_entry.rs:74) · [ShellExecuteW 文档](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shellexecutew#parameters)

### P3

5. **驱动明确拒绝且复查成功时，后续适配器仍会被跳过。** 新逻辑会跳过提交前已拔出的设备，但第一台设备若明确拒绝写入，且程序已成功复查其状态，整批仍会退出。后续设备只能等下一次触发。[批处理分支](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:907) · [协议复查](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/protocol.rs:198)
6. **设备刷新期间，确认服务操作仍会被静默丢弃。** 服务按钮仍可点击，确认时先关闭对话框，随后后台入口因已有设备任务直接返回。安装、卸载、清理和更新都有这条路径。[确认流程](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:89) · [后台入口](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs:192)
7. **服务已禁用时仍显示「已开启」。** 卸载如果停在「已禁用、停止失败」阶段，标题仍按 `installed` 显示为已开启，而详情区也可能隐藏「已安装但未启用」。[gpui_main_view.rs](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs:318)
8. **两项真机冒烟测试会启动测试程序自己。** 手动启用适配器只读测试或头显发现测试时，`current_exe()` 指向 Rust 测试程序。子进程会收到测试程序不识别的 `--driver-worker` 或 `--frame-resolver`，测试会在访问设备之前失败。[适配器测试](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/backend.rs:666) · [头显发现测试](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:1086)

**验证范围**。`git diff --check` 和 `bash -n` 通过，头显重试用模拟 `iw` 验证。Windows 测试在本机离线解析时因缺少 `ssh2` 停止，本机 Rust 工具链也低于项目要求的 1.98。Windows 和 Steam Frame 真机行为仍待验证。仓库工作树干净。

::code-comment{title="[P2] 读取失败后安排下一次检查" body="首次读取失败也要安排一次有界的只读复查。只有确认区域不匹配后才保留写入尝试，避免把临时读取故障计入写入限额。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=59 end=65 priority=2}
::code-comment{title="[P2] 副本更新后保留启动重试入口" body="分别记录副本替换和服务启动的结果。副本已匹配但上次启动失败时，允许再次启动现有服务。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=397 end=413 priority=2}
::code-comment{title="[P2] 导出成功后再替换目标文件" body="将完整导出写入目标目录内的临时文件，读取和刷新成功后再替换已有文件。头显侧的导出也需要相同的写入流程。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs" start=375 end=377 priority=2}
::code-comment{title="[P2] UAC 提权需要保留演示模式" body="将已验证的 --demo 参数传给提权后的进程，并用普通权限启动演示覆盖这条路径。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_entry.rs" start=70 end=74 priority=2}
::code-comment{title="[P3] 明确的单设备失败可以继续批处理" body="把驱动已明确拒绝且复查完成的失败汇总到本批结果。继续处理其他适配器，保留提交结果不确定时暂停整批的保护。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=907 end=911 priority=3}
::code-comment{title="[P3] 确认框应反映操作是否已接受" body="通道忙时保留确认框并显示忙碌状态，或者在确认按钮上明确禁用。当前确认框先关闭，后台可随后丢弃该操作。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=89 end=100 priority=3}
::code-comment{title="[P3] 已禁用的服务应显示实际状态" body="用 enabled 决定已注册服务的状态标签，并显示禁用后的详情，方便用户完成剩余卸载步骤。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_main_view.rs" start=318 end=325 priority=3}
::code-comment{title="[P3] 真机冒烟测试需要启动实际应用二进制" body="从外部集成测试启动构建好的应用，或向测试注入应用路径。头显解析子进程也需要使用同一个实际应用入口。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/backend.rs" start=371 end=373 priority=3}