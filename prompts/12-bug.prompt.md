审计了 `596efc1`（含）到 `524e4fa` 的 35 个提交，发现 **1 项 P1、3 项 P2**。最需要在发布前处理的是旧版的更新入口。按当前流程发布 `v0.5.0` 后，已安装的 `v0.4.6` 会跳过这个版本，并可能仍显示“当前已是最新版本”。

## 问题一览

::code-comment{title="[P1] 发布附件改名会让 v0.4.6 漏报新版" body="当前发布流程只上传 steam-frame-6ghz-tool-v0.5.0.exe，已发布的 v0.4.6 只接受名为 steam-frame-6ghz-tool.exe 的附件。用 v0.4.6 的实际筛选函数离线验证过，同一个稳定版使用旧文件名时能被发现，换成带版本号的文件名就会被跳过。发布时同时提供旧文件名可保住这次升级入口。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/.github/workflows/release.yml" start=102 end=103 priority=1}

::code-comment{title="[P2] 新流程构建的预发布客户端收不到后续预发布更新" body="发布流程只接受 x.y.z，再通过 GitHub 的 prerelease 标志标记预发布。客户端却根据自身版本是否带预发布后缀来决定是否接收预发布更新。离线验证中，通过新流程构建的 0.5.0 会跳过标记为预发布的 v0.5.1，即使附件名称正确。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/updater.rs" start=30 end=38 priority=2}

::code-comment{title="[P2] 只升级桌面端后，旧头显服务的日志无法导出" body="v0.4.6 从头显的 systemd journal 导出日志。新版只读自启服务的独立日志目录，目录不存在时直接报没有日志。用户更新桌面程序后，如果头显仍在运行原有服务，就无法导出原本可用的诊断记录。独立日志尚未生成时，可以回退到原有 journal 查询。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=488 end=500 priority=2}

::code-comment{title="[P2] DNS 重试期间，扫描会漏掉 SSH 可达的头显" body="解析辅助进程的期限是 2 秒，其中还预留了 250 毫秒用于清理。Windows DNS 客户端会在第 2 秒继续重试，部分网络要等到第 4 秒才会查到可用服务器。旧版的反向解析会等系统返回。新版把这类超时当成没有解析结果，即使 IP 已通过 ping 或 SSH 探测，也不会列出该头显。手动输入 IP 仍可连接。[Microsoft DNS 重试时序](https://learn.microsoft.com/en-us/troubleshoot/windows-server/networking/dns-client-resolution-timeouts)" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/frame.rs" start=255 end=265 priority=2}

## 验证

两个更新筛选问题已通过离线用例复现。固定提交的 Windows x64 应用和测试代码均通过 Clippy 交叉编译检查，Bash 语法检查和 `git diff --check` 也已通过。**Windows 实机启动、驱动写入、服务触发和头显重启仍待验证。**

当前对话已命名为 `1209｜EXP｜审计修复补丁的回归风险`。