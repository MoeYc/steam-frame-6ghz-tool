审计了 `596efc1` 到 `7f6448f` 的 15 个提交，包含起始提交，排除了文档。**复现了两处会阻断 Windows 发布的 Clippy 错误，还发现了四处运行风险。**

### Windows 构建与发布

Rust 1.98 使用锁定依赖，通过了完整应用及测试代码的 `x86_64-pc-windows-gnu` 交叉类型检查。严格 Clippy 检查失败。发布工作流会在编译 release EXE 前运行同样的 `-D warnings` 检查，下面两处都会挡住发布。[Windows 发布工作流](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/.github/workflows/release.yml:56)

::code-comment{title="[P1] 嵌套条件阻断 Windows 发布" body="Rust 1.98 的 Clippy 在这里触发 `collapsible_if`，发布流程的 `-D warnings` 会令检查失败。用 let-chain 合并退出码和管道状态判断，保留最后一次管道读取。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs" start=289 end=290 priority=1}

::code-comment{title="[P1] 进程测试触发发布 lint 错误" body="`.ok().expect()` 触发 Rust 1.98 的 `clippy::ok_expect`。发布流程检查 `--all-targets`，因此测试代码里的这一处也会阻断发布。直接在 Result 上调用 `.expect()`，同时保留 PowerShell 启动失败的原始错误。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs" start=437 end=438 priority=1}

### Windows 运行风险

::code-comment{title="[P2] 服务初始化失败后会丢失重试入口" body="StartServiceW 返回成功时，SCM 可能仍处于 START_PENDING。服务还会在读取日志配置、打开日志目录之前先报告 RUNNING。如果随后初始化失败，更新端已经删除待启动标记，GUI 就只显示退出码，无法重试启动。应在服务确认初始化完成后清除标记。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/service.rs" start=444 end=450 priority=2}

::code-comment{title="[P2] 受限 Windows Job 会导致辅助进程无法启动" body="每个辅助进程都要求加入新的 Job。若宿主已经处在设置了 UI 限制的 Windows Job 中，系统可能拒绝嵌套，导致适配器枚举、PowerShell 设置和头显解析一起失败。扫描还会吞掉启动错误，表现为没有找到头显。应覆盖受限宿主，并把启动失败和正常无结果区分开。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/windows_process.rs" start=199 end=203 priority=2}

::code-comment{title="[P2] 日志 I/O 阻塞时窗口可能无法正常退出" body="导出会无限等待日志线程确认刷新，而导出未完成时关窗会被拦截。正常关窗后，主线程也会阻塞等待日志线程结束。Windows 存储长时间卡在同步写入或刷新时，用户可能既无法完成导出，也无法正常退出。应为导出和退出等待加上限，并反馈日志是否保存完整。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/logs.rs" start=485 end=493 priority=2}

::code-comment{title="[P3] 一份服务日志打不开会使整个导出失败" body="若某份服务日志被拒绝共享读取，或日志目录校验失败，stream_service 的错误会中止整个导出。即使程序日志已成功读取，用户也拿不到导出文件。应保留可读取的程序日志，并在导出中注明服务日志缺失及原因。" file="/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/src/gpui_state.rs" start=399 end=403 priority=3}

服务启动和 Job 嵌套的判断已对照 Win32 文档。[StartServiceW](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-startservicew) · [嵌套 Job](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs)

### 验证边界

**Windows 原生 MSVC 链接、测试执行和真机行为仍待验证。** 当前发布检查只在标签推送或手动触发时执行。要防止 macOS 上提交的修复到发布时才暴露 Windows 问题，应在合并前由 Windows CI 跑 `cargo test --locked`、严格 Clippy 和 release 构建，再用真机覆盖服务更新失败后的重试、适配器枚举和写后复查。[发布触发条件](/Users/sakina/Documents/code/github.com/toorux/steam-frame-6ghz-tool/.github/workflows/release.yml:3)

仓库未改动。当前对话已命名为 `1209｜FIX｜审计 Windows 修复兼容性`。