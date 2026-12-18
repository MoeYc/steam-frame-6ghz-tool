# 开发指南

## 构建

在仓库根目录运行 `just build`。Windows 使用本机 MSVC 工具链，macOS 交叉编译 Windows x64。两者都生成 `dist/steam-frame-6ghz-defensive-dragon-v{version}.exe`。

先运行 `just check-build` 检查缺少的工具。直接运行 `just build` 也会执行同样的检查。

- **Windows** 安装 just、Rust 1.98 或更新的 x64 MSVC 工具链、Visual Studio C++ Build Tools、带 `rc.exe` 和 `fxc.exe` 的 Windows 10/11 SDK，以及原生 Windows Perl（例如 Strawberry Perl）。
- **macOS** 安装 Xcode 命令行工具和 Rustup，再执行以下命令。首次构建需要联网获取 Rust 依赖、Windows SDK、固定版本的 OpenSSL 静态库和着色器编译源码。

```bash
brew install just python mingw-w64 bison make pkgconf
rustup toolchain install 1.98.0 --profile minimal
cargo +1.98.0 install --locked cargo-xwin --version 0.19.2
just check-build
just build
```

macOS 会从校验过的上游源码生成 GPUI 着色器。产物缓存在 `target/packaging/macos/`，每次复用前核对 SHA-256。

在 Windows 上可用 `./scripts/test-ssh-handshake.ps1` 检查现代 OpenSSH 握手。它在本机回环地址启动临时 OpenSSH，验证 Curve25519、Ed25519 和主机指纹。普通打包无需运行，发布流程保留这项兼容性检查。

如需在 Windows 手动运行两项只读真机测试，先构建应用并连接兼容适配器和 Steam Frame。将示例地址换成 Steam Frame 的实际 IPv4 地址。

```powershell
cargo build --locked
$env:STEAM_FRAME_TEST_EXE = (Resolve-Path 'target/debug/steam-frame-6ghz-tool.exe').Path
cargo test --locked readonly_adapter_status -- --ignored --nocapture
$env:FRAME_TEST_IP = '192.168.1.42'
cargo test --locked discovers_frame_without_authentication -- --ignored --nocapture
```

## 发布

运行 `just up-version major`、`just up-version minor` 或 `just up-version patch`，同步更新 `Cargo.toml` 和 `Cargo.lock`。版本提升脚本需要 Python 3，在 Windows 上通过 Git Bash 运行。

提交版本后，在 **Actions → Build and release → Run workflow** 选择要发布的分支，填写与代码一致的 `x.y.z` 版本，按需勾选 `prerelease`。流程会校验版本、测试并构建，然后以 `v{version}` 为标题发布 `steam-frame-6ghz-defensive-dragon-v{version}.exe`。

## 运行诊断

- 桌面日志默认写入运行程序的 Windows 账号对应的 `%LOCALAPPDATA%\SteamFrame6GHzTool\logs\`。使用 `--portable-logs` 时，日志写到 EXE 旁的 `steam-frame-6ghz-tool-cache\logs\`。若 UAC 使用了另一个管理员账号的凭据，可在「运行诊断」确认实际日志位置。
- Windows 自动应用服务的日志和状态位于 `%ProgramData%\Steam Frame 6 GHz Tool`，仅 SYSTEM 和管理员可访问。服务副本位于 `%ProgramFiles%\Steam Frame 6 GHz Tool`。启动错误也会写入 Windows 应用程序事件日志，事件来源为 `SteamFrame6GHzAutoApply`。服务日志目录因访问权限变动而归档时，会移至 `%ProgramData%\Steam Frame 6 GHz Tool Archives`。「运行诊断」可以预览并导出当前和归档日志。
- Windows 桌面日志按来源轮转，服务日志独立轮转。每份最多 1 MiB，每类最多保留 16 份，超过 30 天的日志在后续清理或轮转时删除。SteamOS 自启脚本在头显的 `/var/lib/steam-frame-6ghz-tool/logs/` 下保留最多四份日志，每份最多 128 KiB。
- SteamOS 自启诊断使用当前服务实例的回读结果和头显实时区域，并保存独立日志及本次开机的近期 systemd journal 快照。SSH 密码保存在当前 Windows 账号的凭据管理器，按头显 IP、用户名及已信任的主机指纹区分。日志不记录密码。

## SteamOS 自启限频

- 脚本先读取全局区域和无线设备区域。两者均为 US 时只监听事件，每 30 分钟复查一次。无法确定无线设备时按 5、10、20、40、60 秒退避，读取失败不消耗写入额度。
- 限频记录保存在脚本同目录的 `regdom-watch.attempts`。只统计本次系统启动的 Boot ID，按 `CLOCK_BOOTTIME` 计算滚动窗口。重启服务、升级脚本或休眠唤醒都不会重置额度。只有缺少 Boot ID 的旧版单列记录在首次迁移时需要用系统时间估算记录年龄。
- 同一次开机内，每 3600 秒最多预留 3 次自动写入，间隔至少 5 秒。先加锁并原子保存记录，再请求写入，失败也占用额度。写入后约 5 秒回读，连续未确认成功时，第 2 次和第 3 次尝试分别至少间隔 30 秒和 90 秒。回读成功仅解除连续失败退避，已用额度仍计入滚动窗口。服务重启后在首次确认 US 前保守地把窗口内的尝试视为未确认。
- `LIMITED` 表示等待冷却，`STATE_ERROR` 表示无法安全读取或保存记录，脚本会暂停写入并重试。`READY` 只表示监听器就绪。用「读取自启诊断」核对当前服务实例的 `VERIFIED` 或 `REPAIRED` 以及实时区域。
- 运行 `python3 -B scripts/test-frame-regdom-watch.py` 可用模拟时钟和无线设备验证限频。真实 timerfd 测试仅在 Linux 上执行。
