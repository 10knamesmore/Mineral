<div align="center">

# Mineral

**多源音乐播放器**

[![CI](https://github.com/10knamesmore/Mineral/actions/workflows/ci.yml/badge.svg)](https://github.com/10knamesmore/Mineral/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/mineral?style=flat-square&logo=rust)](https://crates.io/crates/mineral)
[![AUR](https://img.shields.io/aur/version/mineral?style=flat-square&logo=archlinux)](https://aur.archlinux.org/packages/mineral)
[![License: AGPL v3][license-badge]][license]
![Rust](https://img.shields.io/badge/rust-1.96%2B-orange?style=flat-square&logo=rust)
![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-blueviolet?style=flat-square)

名字取自 [Mineral](<https://en.wikipedia.org/wiki/Mineral_(band)>) —— 90s emo / post hardcore 乐队。

<img src="https://github.com/user-attachments/assets/98f5e3bb-ada8-407e-8241-021557bf4073" alt="Mineral 曲库视图:歌单 / 封面 / 歌词 / 频谱" width="800"/>

<img src="https://github.com/user-attachments/assets/de1ba054-c913-4387-bcf2-8fe4461c98a8" alt="Mineral 搜索:来源过滤 / 艺人 / 单曲 / 专辑" width="800"/>

<img src="https://github.com/user-attachments/assets/c80eaf83-010b-4c2a-a72c-9951486a5acb" alt="Mineral 模糊搜索:拼音命中 / 歌单内命中高亮" width="800"/>

<img src="https://github.com/user-attachments/assets/fce33557-67f4-433f-b54f-16201cbf2c1d" alt="Mineral 全屏沉浸态:封面 / 逐字歌词 / 频谱" width="800"/>

</div>

## before use

`mineral` 会尽可能做什么:

- 帮助无缝聚合多个音乐源的音乐, 提供一个流畅, 简洁, 统一, 低阻力, 愉快的查找 - 播放的体验
- 在绝大多数场景中, `mineral` 可以看成一个只读的播放器

`mineral` 不会:

- 提供帮你管理/编辑各个音乐源相关的功能, 如增加/删除/移动/重命名, 请到对应的专用客户端操作
- 接入任何音乐源的`算法`/`推荐`/`排行榜` 相关功能
- 在 tui 中加入鼠标支持

## 特性

- **流畅的终端动画** — 页面切换、全屏展开、列表滚动、菜单开合与歌词滚动都有过渡动画。
- **随音乐变化的配色** — 从专辑封面提取主题色，用于频谱和全屏背景；背景随音乐响度变化。
- **Seek 与 Gapless** — 支持流式播放中的进度跳转，以及跨音乐源的无缝切歌。
- **逐字歌词与音频可视化** — 逐字歌词高亮，提供频谱柱、示波器、瀑布和地形四种可视化样式。
- **多源整合** — 在同一个界面浏览各音乐源的资源，将不同来源的歌曲加入同一个播放队列，创建跨源歌单。
- **Client / Daemon 分离** — 播放由独立后台进程负责，可配置关闭界面后继续播放；多个客户端共享播放队列和状态。

## 安装

运行 TUI 需安装 [Nerd Font](https://www.nerdfonts.com/)

### Arch Linux(AUR)

```bash
paru -S mineral   # 或 yay -S mineral
```

### Nix

<details>
<summary><b>直接试用</b></summary>

无需写任何配置, 临时运行一次:

```bash
nix run github:10knamesmore/Mineral
```

也可以装进 profile, 之后像普通命令一样启动:

```bash
nix profile install github:10knamesmore/Mineral
```

</details>

<details>
<summary><b>声明式安装</b></summary>

把本仓库加入 flake 输入:

```nix
{
  inputs.mineral.url = "github:10knamesmore/Mineral";
}
```

NixOS:

```nix
{
  environment.systemPackages = [ inputs.mineral.packages.${pkgs.stdenv.hostPlatform.system}.default ];
}
```

home-manager:

```nix
{
  home.packages = [ inputs.mineral.packages.${pkgs.stdenv.hostPlatform.system}.default ];
}
```

</details>

### Cargo(Linux / macOS,从源码安装)

```bash
# 最新发布版(crates.io)
cargo install --locked mineral

# 跟随主分支
cargo install --locked --git https://github.com/10knamesmore/Mineral mineral
```

需要 Rust ≥ 1.96 与下列系统依赖。

<details>
<summary><b>源码构建依赖</b></summary>

| 平台            | 依赖                                                          |
| --------------- | ------------------------------------------------------------- |
| Arch Linux      | `pacman -S alsa-lib openssl pkgconf cmake nasm`               |
| Debian / Ubuntu | `apt install libasound2-dev libssl-dev pkg-config cmake nasm` |
| macOS           | `brew install cmake`；Intel Mac 另需 `brew install nasm`      |

```bash
git clone https://github.com/10knamesmore/Mineral && cd Mineral
cargo build --release
```

</details>

## 快速上手

```bash
mineral                          # 启动 TUI(没有 daemon 会自动拉起)
mineral channel netease login    # 扫码登录
```

<details>
<summary><b>daemon 模式</b></summary>

播放核心跑在独立 daemon 进程,TUI 只是它的一个 client:

| 用法             | 行为                                                            |
| ---------------- | --------------------------------------------------------------- |
| `mineral`(默认)  | 没有 daemon 就自动拉起一个;**退出 TUI 时带走自己拉起的 daemon** |
| `mineral serve`  | 手动起常驻 daemon                                               |
| `mineral status` | 命令行查看当前播放状态                                          |
| `mineral stop`   | 让 daemon 优雅退出;没在跑时也算成功(幂等)                       |

</details>

## 快捷键

<details open>
<summary><b>全局</b></summary>

| 键        | 动作                                            |
| --------- | ----------------------------------------------- |
| `Space`   | 播放 / 暂停                                     |
| `n` / `p` | 下一首 / 上一首(`p` 在播放 > 3s 时回到本曲开头) |
| `←` / `→` | 后退 / 前进 5s(`Shift` 加持 30s)                |
| `+` / `-` | 音量 ±5(别名 `=` / `_`)                         |
| `m`       | 循环模式:顺序 → 随机 → 列表循环 → 单曲循环      |
| `z`       | 进 / 退全屏沉浸态                               |
| `Tab`     | 播放队列浮层                                    |
| `t`       | 歌词副轨:原文 → 翻译 → 罗马音                   |
| `x`       | 关闭通知卡片(连按逐条关)                        |
| `s`       | 打开搜索(进入在线搜索视图)                      |
| `q`       | 退出(带确认)                                    |
| `?`       | 打开快捷键帮助(app 内完整键表)                  |

`ctrl-c`(退出tui, 不动daemon) 与 `shift + q`(退出tui与daemon) 无法重映射

</details>

<details>
<summary><b>collections & tracks</b></summary>

| 键                        | 动作                  |
| ------------------------- | --------------------- |
| `j` / `k`(或 `↓` / `↑`)   | 上下移动 1 行         |
| `J` / `K`                 | 上下移动 7 行         |
| `g` / `G`                 | 跳到行首 / 末         |
| `Ctrl-d` / `Ctrl-u`       | 下 / 上滚             |
| `Ctrl-f` / `Ctrl-b`       | 翻页                  |
| `l` / `Enter`             | 进入歌单 / 播放选中曲 |
| `h` / `Esc` / `Backspace` | 返回                  |
| `/`                       | 搜索(fuzzy + 拼音)    |
| `f`                       | 切换 favorate         |
| `d`                       | 下载                  |
| `Ctrl-l`                  | 进入详情页            |
| `[` / `]`                 | 详情页分区切换        |
| `o`                       | 操作菜单              |
| `y`                       | 复制菜单              |

</details>

<details>
<summary><b>播放队列浮层(<code>Tab</code> 打开)</b></summary>

| 键                  | 动作                    |
| ------------------- | ----------------------- |
| `c`                 | 光标跳回在播条目        |
| `Ctrl-j` / `Ctrl-k` | 选中条目下移 / 上移一格 |

</details>

<details>
<summary><b>搜索输入态</b></summary>

| 键                 | 动作                  |
| ------------------ | --------------------- |
| 字符 / `Backspace` | 增 / 删过滤词         |
| `←` / `→`          | 移动光标)             |
| `Home` / `End`     | 光标跳首 / 尾         |
| `Enter`            | 退出输入态,过滤词保留 |
| `Esc`              | 清过滤词 + 退出输入态 |

</details>

## 路径

遵循 XDG Base Directory:

| 用途                          | 路径                                                |
| ----------------------------- | --------------------------------------------------- |
| Daemon 配置与音乐脚本         | `~/.config/mineral/daemon.lua`                      |
| TUI 配置与本地界面脚本        | `~/.config/mineral/tui.lua`                         |
| 数据(凭证、统计、per-song KV) | `~/.local/share/mineral`                            |
| 缓存(封面、音频流缓存)        | `~/.cache/mineral`                                  |
| 下载导出                      | `~/Music/mineral`                                   |
| 日志                          | `~/.cache/mineral/mineral.log.YYYY-MM-DD`(按天轮转) |

## 开发

```bash
scripts/check.sh                          # release workspace tests + custom lint
cargo snap                                # test + review insta snap
cargo clippy
cargo fmt
cargo dylint --all -- --locked --workspace --all-targets  # custom lint
cargo run --release                      # run TUI
```

## 第三方客户端 (Third-party clients)

以下是由社区维护的第三方客户端（注：目前 IPC 协议仍在演进且要求客户端与 daemon 版本严格一致，第三方客户端需跟随特定 Mineral 版本更新）：

- **[Oh-My-Mineral](https://github.com/WeissHymmnos/Oh-My-Mineral)** — 基于 Qt 6 的跨平台桌面图形客户端，支持专辑封面动态取色、逐字歌词滚动、频谱可视化、迷你播放器以及 `daemon.lua` 图形化配置（内置匹配版本的 daemon，提供 Linux `.rpm` / `.deb`、macOS `.dmg` 与 Windows 发行包）。

## 致谢

感谢以下项目带来的启发与参考:

- [ratatui](https://github.com/ratatui/ratatui) — 优秀的 Rust TUI 框架
- [yazi](https://github.com/sxyazi/yazi) — 终端文件管理器,图像渲染细节上学到很多
- [go-musicfox](https://github.com/go-musicfox/go-musicfox) — 设计与交互上的参考
- [YesPlayMusic](https://github.com/qier222/YesPlayMusic) — 歌词解析的参考
- [termusic](https://github.com/tramhao/termusic) — 同类 Rust TUI 播放器,值得借鉴的工程实践

## 许可证

Copyright (C) 2025-2026 wanger

[AGPL-3.0-or-later][license] with the [EndSerenading Exception][exception]

[license-badge]: https://img.shields.io/badge/license-AGPL--3.0--or--later-blue?style=flat-square
[license]: LICENSE
[exception]: LICENSE#L665
