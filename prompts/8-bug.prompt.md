## 问题一览

共发现 **7 项问题，5 项 P2，2 项 P3**。优先处理头显自启漏修和 SSH 超时误判，两者都可能让用户看到的结果与设备实际状态不一致。

| 优先级 | 问题 | 触发条件与影响 |
|---|---|---|
| P2 | **头显发现区域异常后，可能一直没有修复** | 区域变化事件漏收，或一次临时错误导致写入额度登记失败后，半小时巡检只记录异常，不安排修复。区域可能一直停在非 US，直到收到新事件或服务重启。两条路径均已用模拟输入复现。 [巡检逻辑](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh:155) |
| P2 | **SSH 命令可能在约 8 秒后被误判为失败** | 命令读取循环预留了 60 秒，但单次阻塞读取约 8 秒就会返回错误。例如卸载时 `systemctl stop` 等待服务退出超过 8 秒，客户端会先报失败，此时远端操作可能尚未结束，实际结果待确认。 [SSH 读取逻辑](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:701) · [libssh2 超时语义](https://libssh2.org/libssh2_session_set_timeout.html) |
| P2 | **头显自启可能在事件监听就绪前报告安装成功** | 安装脚本在重启服务 2 秒后检查 `is-active` 并写入成功标记。`Type=simple` 在脚本初始化前就可显示为 active，而脚本最多等待约 30 秒才开始监听。如果无线接口延迟出现，或随后事件订阅失败，界面仍可能已提示成功。 [安装确认](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:911) · [systemd 启动语义](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html#Type=) |
| P2 | **Windows 自动应用可能漏掉后插入的第二个接收器** | 一台接收器已在线时插入第二台，如果首次查询时新设备尚未同时出现在 CIM 和 WLAN 清单里，旧设备就足以让服务结束就绪等待。本轮只处理旧设备，新设备可能要等下次触发或手动设置。 [自动应用枚举](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs:1185) · [设备清单匹配](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/backend.rs:195) |
| P2 | **SSH 远端进程被信号终止时可能显示成功** | 代码只读数值退出码。SSH 服务端如果只发送 `exit-signal`，libssh2 的数值退出码仍可能是初始值 `0`。因此远端脚本被系统终止后，界面可能显示自启服务已安装或已卸载。 [退出状态处理](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs:716) · [libssh2 退出信号接口](https://libssh2.org/libssh2_channel_get_exit_signal.html) |
| P3 | **Windows 受限 Job 环境下，取消操作可能遗留 PowerShell 进程** | 宿主限制嵌套 Job 时，超时或取消走只终止直接子进程的分支。如果驱动辅助进程正在等待 PowerShell 完成 CIM 查询，PowerShell 可在操作返回后继续运行，直到自身退出或宿主清理。 [进程回收分支](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs:364) · [Windows 进程终止语义](https://learn.microsoft.com/en-us/windows/win32/procthread/terminating-a-process) |
| P3 | **升版本脚本被强制终止后可能无法重试** | `just up-version` 用目录作为锁，进程被强制结束时会留下锁目录，后续一直提示已有更新在进行。如果恰好在替换两个文件之间中断，`Cargo.toml` 和 `Cargo.lock` 还会留下不同版本。 [版本更新脚本](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/scripts/up-version.py:52) |

## 验证范围

以提交 `c71457d` 为基线，并复核了表中问题在当前工作区的对应代码。头显巡检脚本通过 `bash -n`，漏收事件和临时登记失败两种场景均用模拟 `iw` 输入复现。其余问题依据代码路径和平台行为确认，未在 Windows 或 SteamOS 真机上做端到端验证。

::code-comment{title="[P2] 周期巡检发现异常时应安排修复" body="发现区域不符时应进入现有的限频修复流程。给临时额度登记失败安排有界重试，确保恢复不依赖后续事件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=155 end=163 priority=2}
::code-comment{title="[P2] 命令读取需要遵守同一截止时间" body="为 SSH 命令统一读取和关闭阶段的截止时间，并在操作可能已提交时将超时结果标记为待确认。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=701 end=705 priority=2}
::code-comment{title="[P2] 确认事件监听就绪后再写入安装标记" body="用监听进程的就绪确认决定何时写入安装标记，并让启动失败返回给调用方。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=913 end=921 priority=2}
::code-comment{title="[P2] 等待本次触发对应的接收器就绪" body="首次查询只找到已有接收器时，保留对本次到达设备的有限就绪等待。对已处理设备继续维持按需写入。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1185 end=1187 priority=2}
::code-comment{title="[P2] 检查 SSH 远端退出信号" body="关闭通道后检查 exit_signal。收到远端终止信号时向调用方返回失败或结果待确认。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=716 end=719 priority=2}
::code-comment{title="[P3] 受限 Job 分支也需要回收查询进程" body="在无法创建私有 Job 的分支中，让驱动辅助进程和 PowerShell 查询受同一取消流程约束。验证宿主持有 Job 时，取消后 PowerShell 已退出。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs" start=364 end=370 priority=3}
::code-comment{title="[P3] 升版本操作需要支持中断恢复" body="使用随进程退出释放的锁，并保存足够的暂存状态，使下一次运行能恢复两个版本文件之间的中间状态。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/scripts/up-version.py" start=61 end=65 priority=3}