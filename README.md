<p align="center"><img src="assets/icon.png" alt="Steam Frame 6 GHz 设置工具图标" width="128"></p>

<h1 align="center">Steam Frame 6 GHz 设置工具</h1>

<p align="center">查看 Steam Frame USB 适配器的国家码和 6 GHz 状态，并将运行地区设置为 US。程序不会修改驱动文件，仅支持 Windows 10/11 x64。</p>

<p align="center">
  <a href="https://github.com/toorux/steam-frame-6ghz-tool/actions/workflows/release.yml"><img src="https://github.com/toorux/steam-frame-6ghz-tool/actions/workflows/release.yml/badge.svg" alt="构建状态"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D4" alt="Windows x64">
  <a href="https://github.com/toorux/steam-frame-6ghz-tool/releases"><img src="https://img.shields.io/github/v/release/toorux/steam-frame-6ghz-tool" alt="最新版本"></a>
</p>


## 目录

- [开始使用](#开始使用)
- [自动应用](#自动应用)
- [运行诊断](#运行诊断)
- [头显设置](#头显设置)
  - [使用程序设置](#使用程序设置)
    - [如何查看 Frame IP](#如何查看-frame-ip)
    - [Frame 如何开启SSH](#frame-如何开启ssh)
  - [手动设置](#手动设置)
- [常见问题](#常见问题)
- [注意](#注意)
- [构建](#构建)
- [发布](#发布)

## 开始使用

从 [Releases](https://github.com/toorux/steam-frame-6ghz-tool/releases) 下载最新程序。桌面程序默认将日志写到 `%LOCALAPPDATA%\SteamFrame6GHzTool\logs\`。

1. 插入适配器，运行下载的 `steam-frame-6ghz-tool-v{version}.exe`，按提示允许管理员权限。
2. 只有一个匹配设备时自动选中并查询状态；多个设备时，选择后自动查询。
3. 如需更改适配器地区，点击“设置 US”，确认后执行一次并自动复查。

![主窗口：选择适配器、设置 US 与自动应用](docs/images/main-usage-annotated.png)

图示为已设置 US、已开启自动应用的状态；黄色提示表示服务副本待更新，首次运行不一定出现。

> [!TIP]
> 如果 Windows 适配器已显示 `US`，头显仍无法连接，参见[头显设置](#头显设置)。

## 运行诊断

- 「运行诊断」可查看程序、接收器、Windows 自启服务、SteamOS 头显操作和 SteamOS 自启脚本的日志。选择「只看异常」可筛出按日志内容识别的警告和错误。选择「在资源管理器中打开」可用编辑器查看日志文件。对于 Windows 自启服务，资源管理器会打开包含当前及归档日志的临时副本目录。
- 使用 `--portable-logs` 启动可将桌面日志写到 exe 旁的 `steam-frame-6ghz-tool-cache\logs\`。切换日志模式前请关闭当前窗口。默认模式会读取当前 exe 旁的旧日志，并提供打开旧目录的入口。
- 桌面日志目录随运行程序的 Windows 账号确定。若 UAC 使用了另一个管理员账号的凭据，日志会保存在该账号的 LocalAppData 下。可在「运行诊断」查看实际位置。
- 查看 SteamOS 自启脚本的实时状态时，在「头显设置」填写 SSH 信息并选择「读取自启诊断」。诊断以当前服务实例的回读日志和头显实时区域为依据，区分已确认 US、已修复并确认 US、缺少回读证据和区域异常。独立日志和本次开机的近期服务 journal 会保存为本地快照，便于核对启动失败和日志写入异常。
- Windows 端的程序日志、接收器日志、头显操作日志和自启快照按来源轮转。每份最多 1 MiB，每类最多保留 16 份，超过 30 天的日志在后续清理或轮转时删除。Windows 自启服务在 ProgramData 下单独轮转。SteamOS 头显上的独立自启日志最多保留四份，每份 128 KiB。

## 自动应用

> 由于电脑重启或适配器重新插拔后设置可能失效，需要再次操作。若不想每次手动设置，可以开启“自动应用”。

运行程序并允许管理员权限，点击“开启自动应用”并确认。开启后，系统会在开机或适配器重新插入时自动检查，并按需设置为 US；处理完成后自动退出，不会常驻后台。上图 ③ 所示为已开启状态。

- Windows 自动应用服务的文件日志和运行状态均保存在 `%ProgramData%\Steam Frame 6 GHz Tool`，仅 SYSTEM 和管理员可访问。服务程序副本位于 `%ProgramFiles%\Steam Frame 6 GHz Tool`。移动下载的程序无需重新开启服务。
- 服务文件日志每份最多 1 MiB，共保留最多 16 份，启动和轮转时清理超过 30 天的服务日志。启动错误也会写入「事件查看器 → Windows 日志 → 应用程序」，事件来源为 `SteamFrame6GHzAutoApply`。
- 结果不确定或操作中断时会暂停；明确失败会记录日志，不会立即重试。
- 卸载服务不会删除日志，也不会恢复当前 US 状态。
- 可在「运行诊断 → Windows 自启服务」预览或导出日志。若资源管理器曾为个人账号永久授予访问权限，卸载或重装时会把可识别的旧目录移到 `%ProgramData%\Steam Frame 6 GHz Tool Archives` 下，按 UTC 日期和时间命名。重装会创建新的受保护目录，归档日志仍可预览和导出。
- 程序更新后，如服务副本与当前程序不同，“更新服务”按钮会高亮。确认后替换服务副本，保留服务配置和已有日志。旧版历史文件留在原位置，更新后的服务将新日志写入 ProgramData。服务正在执行或已暂停时暂缓更新。
- 自动应用先读取国家码和 6 GHz 状态，只有读取正常且确需更改时才提交一次设置。

## 头显设置

如果 Windows 适配器已显示 `US`、`6 GHz 可用`，但 Frame 仍无法连接，可以进一步检查头显的无线监管区域。

下方提供程序设置和手动设置两种方式；不熟悉命令行，建议选择程序设置。

### 使用程序设置

先在 Frame [开启 SSH](#frame-如何开启ssh)并设置密码，确保电脑与头显在同一局域网。然后点击主窗口右上角的“头显设置”（下图 ①）。

![主窗口：头显设置入口](docs/images/main-headset-entry-annotated.png)

1. 在子窗口选择扫描到的 `frame`；若未扫描到，可手动填写头显 IP。查看方法见[如何查看 Frame IP](#如何查看-frame-ip)。
2. 用户名默认为 `steamos`。填写 SSH 密码，然后点击“连接并设置”。下图中的 IP 已遮盖，实际使用时请填写自己的头显地址。

![头显设置：选择设备、填写连接信息并预览命令](docs/images/headset-settings-annotated.png)

3. 第一次连接时核对目标和 SSH 主机指纹。程序会按需设置运行时 `US`、启用永久配置，并安装头显自启服务，在开机或区域变化时检查并按需恢复 `US`。完成后请自行重启，并用 `iw reg get` 确认 `global` 和头显无线设备的区域均为 `US`。

SSH 登录成功后，程序会把密码保存在当前 Windows 账号的凭据管理器中。凭据按头显 IP、SSH 用户名和已信任的主机指纹区分。重新打开程序时会恢复上次成功连接的目标，并在密码框中自动填入对应密码。主机指纹变更后需要重新核对并输入密码。密码不会写入日志。

#### 管理头显自启服务

- 自启服务在基础系统就绪后直接运行 Python 脚本，监听无线区域和设备配置事件。写入区域设置或自启文件前，程序会在头显上只读检查 Python、systemd、RAUC 持久化规则、无线事件订阅和区域读取。`iw reg get` 中有且仅有一个标记为 `(self-managed)` 的 PHY 时选用该设备。没有此标记时，使用唯一列出的 PHY。健康状态下每 30 分钟兜底巡检。事件合并后两次检查至少间隔 5 秒，区域读取持续失败时最多退避到 60 秒。只有读到全局或所选 PHY 的区域不符时才会尝试设置 US，每小时最多尝试 3 次。
- “导出头显日志”将实时诊断结论、systemd 和无线区域回读、本次开机的近期服务 journal，以及头显上保留的独立日志写入同一份 TXT。采集不到的来源会在文件内注明。独立日志按文件从旧到新排列，最多四份，每份 128 KiB。旧版服务更新后会开始生成独立日志。
- “卸载头显自启服务”会停止服务，清理开机链接、服务文件、新旧脚本、备份、安装临时文件、限频状态和独立日志。运行时及永久配置中的 `US` 设置会保留，系统共享 journal 由 SteamOS 自行轮转。

#### 如何查看 Frame IP

在头显中打开“设置 → 互联网”，查看与电脑网络互通的已连接网络。下图以 Wi-Fi 为例；使用有线连接时也可查看其 IP。

![在头显互联网设置中打开已连接的 Wi-Fi](docs/images/frame-ip-network-annotated.png)

在网络详情的“IPv4 地址”区域，找到“IP 地址”一行，把该地址填入程序的“头显 IP 地址”输入框；不要填 MAC 地址或子网掩码。图片中的网络名称、MAC 和实际 IP 均已遮盖。

![在已连接网络的详情中查看 IPv4 地址](docs/images/frame-ip-details-annotated.png)

#### Frame 如何开启SSH

1. 在 Frame 中打开“设置 → 系统”，开启“启用开发者模式”（图中 ①②）。

![在系统设置中启用开发者模式](docs/images/frame-enable-developer-mode-annotated.png)

2. 打开设置侧栏底部出现的“开发者”页面，找到“用户密码”，点击“设置用户密码”或“更改用户密码”并完成设置（图中 ③④）。截图中的按钮显示“更改用户密码”，因为该设备已经设置过密码。

![在开发者设置中设置用户密码](docs/images/frame-set-user-password-annotated.png)

3. 确保电脑和头显在同一局域网，然后从电脑尝试连接：

```sh
ssh steamos@frame
```

若主机名 `frame` 无法解析，按[如何查看 Frame IP](#如何查看-frame-ip)找到头显地址，再执行 `ssh steamos@<头显IP>`。登录密码就是上一步设置的用户密码。

### 手动设置

> [!IMPORTANT]
> 不熟悉命令行时，建议使用上面的[程序自动设置](#使用程序设置)。如果已通过程序完成了设置，可以跳过本节。

通过 SSH 连接到 Frame，或直接在 Frame 中打开终端。先查看当前区域及配置：

```sh
iw reg get
grep -nE '^(#)?WIRELESS_REGDOM=' /etc/conf.d/wireless-regdom
```

若区域不是 `US`，先设置本次运行时区域：

```sh
sudo iw reg set US
```

如果配置中存在且仅存在一条 `#WIRELESS_REGDOM="US"`，可取消注释以便重启后继续使用：

```sh
sudo sed -i 's/^#WIRELESS_REGDOM="US"$/WIRELESS_REGDOM="US"/' /etc/conf.d/wireless-regdom
grep '^WIRELESS_REGDOM=' /etc/conf.d/wireless-regdom
```

若原本已是 `WIRELESS_REGDOM="US"`，不用再次修改。确认 `grep` **只输出一条**有效配置：

```text
WIRELESS_REGDOM="US"
```

若文件内容不是上述两种情况，先不要运行 `sed`；程序自动设置也会在预检异常时停止。确认配置后，自行重启头显：

```sh
sudo reboot
```

重启完成后，再执行：

```sh
iw reg get
```

确认 `global` 和头显无线设备的区域均显示为 `US`，随后重新进行配对。

如果原本是注释行、且这次按教程启用了它，如需恢复原配置，执行：

```sh
sudo sed -i 's/^WIRELESS_REGDOM="US"$/#WIRELESS_REGDOM="US"/' /etc/conf.d/wireless-regdom
sudo reboot
```

## 常见问题

- 未找到适配器：检查连接和驱动，再点击“刷新设备”。
- 提示权限不足：确认启动时已允许管理员权限。
- 未找到头显：确认电脑与头显在同一局域网且 SSH 已开启，或手动输入头显 IP。

## 注意

- 当前程序仅在有限环境下测试，尚未经过广泛验证，不保证在所有设备、系统及驱动版本上正常工作。
- 支持 Windows 10/11 x64。程序通过适配器的实际状态响应判断能否设置，失败原因会记录在日志中。
- 设置仅影响运行时状态，不会永久写入适配器；未开启自动应用时，重启或重新插拔后可能需要再次设置。
- 使用时关闭其他适配器诊断工具。操作失败或结果不确定时，先查看日志，稍后刷新查询。
- 驱动和服务日志保留原文。
- 仅用于授权的屏蔽实验环境。设置 US 会改变无线运行策略，请遵守所在地无线电规定。

## 构建

在仓库根目录运行 `just build`。Windows 使用本机 MSVC 工具链，macOS 交叉编译 Windows x64。两者都生成 `dist/steam-frame-6ghz-tool-v{version}.exe`。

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

提交版本后，在 **Actions → Build and release → Run workflow** 选择要发布的分支，填写与代码一致的 `x.y.z` 版本，按需勾选 `prerelease`。流程会校验版本、测试并构建，然后以 `v{version}` 为标题发布带版本号的 EXE。
