按 [审计提示](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/prompts/10-improve.prompt.md) 审计了 `7ad69e2` 的 Windows 自启动服务。**优先修复两处：部分生效后仍会解除写入保护，以及服务缺少整次运行的耗时上限。** 诊断页能查看常规日志，但仅凭导出文件，无法可靠判断最近一次开机或插拔是否触发、是否完成，以及失败在哪一步。

### 可用性与故障隔离

::code-comment{title="[P1] 部分生效后会解除写入保护" body="模拟驱动确认接受请求，回读显示国家码从 CN 变为 US，但 6 GHz 仍不可用。当前代码把它归为 NotApplied，服务随即删除暂停标记。下一批仍可向该设备提交设置。应区分完全未变化与部分生效，后者保留暂停标记并记录前后状态。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/protocol.rs" start=268 end=279 priority=1}

::code-comment{title="[P2] 设备枚举成功后过早结束就绪等待" body="冷启动时，设备已出现在 WLAN 列表，仍可能暂时无法读取驱动路径或 IHV 状态。当前批次会直接跳过或记失败，随后退出并等待下次设备通知。应在同一就绪预算内重试明确属于暂时故障、且发生在提交许可之前的检查。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1185 end=1197 priority=2}

::code-comment{title="[P2] 停止时未向 SCM 报告 STOP_PENDING" body="收到停止或关机通知后，回调只设置停止标记。工作线程还可能在等待磁盘同步或回收子进程，此时 SCM 仍显示 RUNNING。应及时报告 STOP_PENDING，并在运行日志中区分取消前未提交、已提交待确认和正常完成。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1142 end=1152 priority=2}

**Windows 兼容边界。** SCM 的设备到达触发器支持开机时已插入和运行中插入两种场景，前提是接收器实际发布的接口类和硬件 ID 与注册值匹配。安装时会主动启动一次，首次成功无法证明设备触发器有效。另外，当前驱动路径校验只接受 `System32\drivers\rtwlanuval.sys`，会拒绝采用 Windows 支持的 Driver Store 路径的安装。目标驱动版本和 Session 0 下的 IHV 权限仍需真机确认。 [服务触发器](https://learn.microsoft.com/en-us/windows/win32/services/service-trigger-events) · [Driver Store](https://learn.microsoft.com/en-us/windows-hardware/drivers/develop/run-from-driver-store) · [IHV 权限](https://learn.microsoft.com/en-us/windows/win32/api/wlanapi/nf-wlanapi-wlanihvcontrol)

### 耗时、执行频率与系统影响

::code-comment{title="[P1] 60 秒预算未覆盖整次运行" body="60 秒只用于就绪和互斥锁等待。每个设备工作进程另取 45 秒，单设备慢路径可接近 105 秒，多设备继续叠加。运行中每批收到新通知还可开启一轮，持续通知可以一直延后退出。应将同一个截止时间传到子进程，并限制单次运行的批次数。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1195 end=1221 priority=1}

::code-comment{title="[P2] 正常触发也会重复启动 PowerShell 并逐条同步日志" body="首次枚举前固定等待 2 秒，随后初次枚举和每台设备的身份复核各启动一次 PowerShell 并查询 CIM。服务还会对每条日志同步磁盘。应立即尝试首次检查，用低开销的本机枚举保留写前身份复核，并在关键阶段集中刷盘。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/backend.rs" start=119 end=127 priority=2}

服务平时按设备事件启动，处理完即退出，空闲时没有常驻轮询。运行中则存在每 10 毫秒一次的子进程轮询，以及冷启动期间的 CIM 和磁盘开销。驱动调用放在子进程中，能限制服务等待响应的时间。Windows 对挂起 I/O 的取消仍取决于驱动，因此整机卡顿、SteamVR 掉帧和串流中断需要实测。 [Windows 进程终止与挂起 I/O](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-terminateprocess) · [Windows 性能记录器](https://learn.microsoft.com/en-us/windows-hardware/test/wpt/built-in-recording-profiles)

### 运行诊断

::code-comment{title="[P2] 运行期日志失败会丢失关键证据" body="服务先清除暂停标记，再写入驱动回读和最终结果。磁盘写失败时，运行期错误或 panic 最终只上报通用错误码，具体原因没有写入备用事件日志。应先持久化最终结果再清除标记，并将写日志失败、异常退出和提交后超时写入备用事件日志。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1076 end=1094 priority=2}

::code-comment{title="[P2] 导出可以遗漏诊断页可见的证据" body="诊断页会读取旧目录和旧版 auto-apply.log，导出只扫描选定目录的轮转文件。SCM 与应用程序事件也未纳入导出，零条服务记录仍可被标为完整。应让预览和导出共用日志来源，并在导出中明确标记缺失来源。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs" start=364 end=372 priority=2}

::code-comment{title="[P2] 日志无法可靠区分触发来源和最近一次结果" body="启动日志统一写成设备触发，即使本次来自安装或更新后的主动启动。诊断页按历史文本统计异常，也没有独立的最近一次运行结果。应记录 SCM 传入的启动来源，并用同一个运行 ID 串起开始、设备、提交、回读和最终结果。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=1329 end=1346 priority=2}

### 验证

从当前源码重新编译并通过了 **6 项协议单元测试**。另用模拟驱动复现了首项问题：国家码已经变化，结果仍被归为 `NotApplied`。Windows 10/11 的冷启动、插拔、关机取消和运行中的 SteamVR 性能仍待真机验证。

当前对话标题已更新为 **1210｜RES｜审计 Windows 自启动运行与诊断**。