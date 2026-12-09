审计发现 **3 项 P2、3 项 P3**。最优先的是安装失败后的状态恢复：兼容性检查可能在区域已经写入后才失败，升级失败也可能留下已启用的新服务，使原本可用的自启失效。

### 启动、SteamOS 兼容性与失败恢复

::code-comment{title="[P2] 升级启动失败会留下新服务并覆盖旧版本" body="安装脚本先替换脚本和 unit、删除旧确认标记并启用服务，再执行 restart。模拟新进程未发出 READY=1 后，安装返回失败，但新文件和启用状态仍然保留，旧版本只剩备份。升级失败时应恢复旧文件和原服务状态。首次安装失败时应清理新建的自启链接。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=1106 end=1113 priority=2}

::code-comment{title="[P2] 自启兼容性预检晚于区域写入" body="连接并设置先执行 apply_settings，可能已经修改运行时区域和 /etc/conf.d/wireless-regdom，随后才检查 Python、systemd、RAUC 持久化规则和 Netlink 监听。任何一项不兼容都会使设置停在部分完成状态。应把可以只读完成的自启预检移到首次写入之前。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=1327 end=1328 priority=2}

::code-comment{title="[P2] 无线设备重新注册后可能永久失去巡检" body="脚本只识别 phy#0。Linux 在分配无线设备时递增 PHY 编号，内置无线设备重新注册为 phy#1 后，正常的 iw 输出会被当成读取失败，服务持续退避且无法修复区域。桌面端也有相同假设。安装预检、巡检和诊断应使用同一套无线设备识别规则。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.py" start=105 end=113 priority=2}

Valve 文档确认 Steam Frame 开发者模式支持 SSH。各 SteamOS 镜像是否具备脚本要求的程序、挂载布局和 RAUC 保留规则，仍需在目标版本上验证。PHY 重新编号有 Linux 内核实现依据。 [Valve 调试文档](https://partner.steamgames.com/doc/steamhardware/steamframe/debugging?l=english) · [Linux PHY 编号分配](https://github.com/torvalds/linux/blob/master/net/wireless/core.c#L581-L629)

### 执行频率、资源占用与卡顿

::code-comment{title="[P3] 休眠唤醒后兜底检查可能继续等待" body="检查截止时间用包含休眠时间的 CLOCK_BOOTTIME 计算，但 Linux select 的等待按暂停期间不走时的单调时钟推进。如果恢复时没有收到 Netlink 事件，即使巡检已到期，服务仍可能继续等待接近 30 分钟。应使用与截止时间一致的唤醒机制，或在恢复时主动触发一次复查。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.py" start=328 end=330 priority=3}

按代码，空闲时每 **30 分钟**回读一次，持续有事件时两次回读至少间隔 **5 秒**，读取持续失败时最多退避到 **60 秒**。区域写入由持久化状态限制为每小时最多 **3 次**，独立日志总上限 **512 KiB**。巡检在独立进程中运行，桌面端 SSH 和日志读取也在后台线程执行。区域写入仍可能改变活动无线连接的可用信道，造成串流卡顿或断连。实际 CPU、内存、功耗和帧时间没有真机数据。 [Linux 等待时钟实现](https://github.com/torvalds/linux/blob/master/fs/select.c#L252-L265) · [Linux 时钟说明](https://docs.kernel.org/core-api/timekeeping.html) · [Linux 无线信道检查](https://github.com/torvalds/linux/blob/master/net/wireless/reg.c#L2346-L2388)

### 诊断可靠性

::code-comment{title="[P3] 后续健康检查会覆盖已修复的结论" body="当前实例先记录 REPAIRED，下一次正常回读再记录 VERIFIED 时，诊断只取最大序号，摘要便从已修复变成仅已回读确认。原始日志还有修复证据，但用户无法从结论得知服务是否真正执行过修复。应分别保留最近修复记录和最新回读状态。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=688 end=697 priority=3}

::code-comment{title="[P3] 独立日志写入失败会被异常筛选隐藏" body="独立日志写入失败时，journal 回退记录沿用原事件级别。成功回读后遇到磁盘满或目录不可写，整条记录仍被分类为 Info，诊断 Tab 的只看异常会隐藏故障。应单独记录写入告警，同时保留原始回读事件供结果判定。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/assets/frame-regdom-watch.py" start=231 end=234 priority=3}

### 验证

现有 **11 个 Python 测试全部通过**。另用模拟 systemd、无线设备和 Rust 诊断样例复现了四个故障场景。验证在本机完成，Steam Frame 冷启动、休眠恢复、系统更新和串流表现，以及 Windows 诊断界面，均未做实机验证。

当前对话已命名为 `1210｜RES｜审计头显自启脚本与运行诊断`。