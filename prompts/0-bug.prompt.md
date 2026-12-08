审计了提交 `2f262fe`，发现 **12 项问题，其中 2 项 P1**。Windows 驱动调用可能卡住服务退出，头显维护服务重启后会丢失重试计数。另有日志内存无上限、扫描取消后线程滞留，以及服务卸载失败后无法继续清理的问题。

## 阻塞与死锁

确认了可能无限等待的调用路径。线程间的循环等待未在本次静态审计中证实。

::code-comment{title="[P1] 驱动调用卡住时，服务无法完成停止" body="WlanIhvControl 在持有全局诊断锁时同步执行。协议的 20 次轮询只限制调用次数，单次调用没有应用层期限。服务收到 STOP 只设置标志，调用卡住时 GUI 操作会持续忙碌，卸载等待 90 秒后只能报错。停止请求若在基线查询期间到达，当前流程随后仍可提交写请求。建议用可监督的辅助进程隔离驱动调用，将停止检查落实到提交边界，并在超时后保留结果待确认状态，禁止自动重发。[Windows 驱动调用](https://learn.microsoft.com/en-us/windows/win32/api/wlanapi/nf-wlanapi-wlanihvcontrol) · [服务停止状态](https://learn.microsoft.com/en-us/windows/win32/services/multithreaded-services)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/backend.rs" start=343 end=358 priority=1}

::code-comment{title="[P2] PowerShell 的超时未覆盖进程回收和管道读取" body="设备枚举已设 20 秒，设置命令已设 25 秒，但超时分支忽略 kill 结果后调用无期限的 wait，两处随后都无期限地 join 读线程。直接子进程退出后，持有管道写端的后代仍能使读线程等待 EOF。建议统一使用一个覆盖进程树终止、管道取消和回收的截止时间。[Windows 管道继承](https://learn.microsoft.com/en-us/windows/win32/ipc/pipe-handle-inheritance) · [Windows Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/settings.rs" start=295 end=306 priority=2}

::code-comment{title="[P2] 重新扫描会叠加尚未退出的工作线程" body="取消标志只在线程之间的探测边界检查，不能中断正在进行的正向或反向 DNS 查询。旧扫描尚未回收时，重新扫描就会再创建 24 个工作线程和一个解析线程。超过 4096 个地址也只弹出提示，确认后一个 /8 仍可遍历约 1678 万个地址。建议限制全局并发、探测总量和扫描时长，并为解析设定可取消的期限。[Windows 反向解析](https://learn.microsoft.com/windows/win32/api/ws2tcpip/nf-ws2tcpip-getnameinfo)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=245 end=255 priority=2}

## 重试边界

::code-comment{title="[P1] 头显服务重启会绕过每小时三次写入限制" body="重试计数只存在脚本进程内。iw event 退出后，脚本可能以成功状态结束，systemd 仍会按 Restart=always 重启它并把计数归零。模拟事件流立即失败时，四次启动在同一小时内发出了四次写请求。应让重试预算跨进程重启有效，并明确区分事件流失败、状态读取失败和已确认的区域偏差。[systemd 重启语义](https://www.freedesktop.org/software/systemd/man/257/systemd.service.html)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=19 end=30 priority=1}

::code-comment{title="[P2] 获取诊断锁失败也会让自动应用持续暂停" body="服务先创建并同步暂停标记，再尝试取锁。CreateMutexW 返回错误时，attempt()? 直接退出，标记会一直保留，尽管本次尚未访问驱动。建议区分提交前失败和提交后结果未知，把持久化保护标记放在真正提交写请求之前。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=474 end=487 priority=2}

## 内存与资源开销

::code-comment{title="[P2] 日志无总量上限，写盘还会阻塞界面" body="程序和头显日志在进程内持续累积，服务日志则把所有保留文件合并成一个字符串。每文件读取上限无法限制总内存，界面还会生成逐行副本。与此同时，界面线程记录每条日志都会同步刷盘。建议给界面日志设定行数和字节上限，在后台批量写盘，导出时流式读取日志文件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs" start=126 end=134 priority=2}

::code-comment{title="[P2] 服务状态轮询反复读取和哈希两份 EXE" body="GUI 约每两秒调用一次 service::state。只要服务已安装，每次都会将当前程序和服务副本完整读入内存，大小相同时再计算两份 SHA-256。普通状态轮询只需查询服务状态，文件比对应在副本发生变化时执行，并采用流式哈希。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=193 end=196 priority=2}

::code-comment{title="[P2] 无关无线事件也会启动一轮状态查询" body="监听器对每一条 iw event 都执行一次 iw reg get 和 awk，去抖发生在查询之后。模拟输入 100 条无关事件时，共执行了 101 次状态查询，其中一次来自启动检查。建议合并事件，并在启动查询前限制检查频率。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.sh" start=57 end=63 priority=2}

::code-comment{title="[P2] 演示模式仍可以启动真实局域网扫描" body="演示模式只跳过初次扫描。重新扫描按钮仍会调用 scan，后者能发出真实的 ICMP 和 TCP 探测。应在扫描入口检查演示状态，并同步禁用对应控件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_frame_view.rs" start=203 end=206 priority=2}

::code-comment{title="[P3] 获取 Program Files 路径失败时漏掉释放" body="SHGetKnownFolderPath 失败后直接返回。Windows 要求无论调用成功与否都释放返回的缓冲区，因此失败时若返回非空指针就会泄漏。建议让 RAII 守卫在检查 HRESULT 前接管指针。[Windows 路径缓冲区契约](https://learn.microsoft.com/windows/win32/api/shlobj_core/nf-shlobj_core-shgetknownfolderpath)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=88 end=101 priority=3}

## 故障恢复

::code-comment{title="[P2] 服务卸载中断后无法通过界面继续清理" body="卸载先删除服务注册，再删除安装文件。文件暂时被占用或进程在此时退出，重试卸载会因服务已不存在而直接返回，重试安装又会拒绝非空目录。应让卸载可恢复，在验证目录归属后继续清理已知残留文件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=435 end=453 priority=2}

::code-comment{title="[P2] SSH 信任文件写入中断会阻断后续连接" body="保存指纹时直接截断并重写 known-hosts.json。进程退出或写盘失败可能留下空文件或半截 JSON，之后所有头显的指纹读取都会失败。建议同目录写临时文件并同步，再原子替换旧文件。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=325 end=333 priority=2}

## 验证

Bash 语法检查通过，两项头显监听问题已用模拟命令复现。Windows 测试未运行成功，离线缓存缺少 `ssh2`，本机 Rust 1.86 也低于项目要求的 1.98。驱动、Windows 服务和真实头显行为仍待实机验证。

仓库保持干净。当前对话已按创建时间命名为 `1209｜RES｜资源管理与可靠性审计`。