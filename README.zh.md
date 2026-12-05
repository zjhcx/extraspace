<div align="center">

# Extraspace

**通过 USB 将 Android 平板变成 GNOME 的真正第二块显示器——原生支持多点触控与摄像头映射。**

[![CI](https://github.com/Tymonoman/extraspace/actions/workflows/ci.yml/badge.svg)](https://github.com/Tymonoman/extraspace/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](https://www.rust-lang.org)
[![GNOME](https://img.shields.io/badge/GNOME-46%2B-4A86CF.svg)](https://www.gnome.org)
[![Wayland](https://img.shields.io/badge/Wayland-native-green.svg)](https://wayland.freedesktop.org)

[English](README.md) | **简体中文**

![在 Android 平板上运行的 Extraspace](assets/demo.gif)

<sub>实机平板录屏。这不是截图，也不是窗口镜像，而是一块真正的 GNOME 显示器——
通过 USB 数据线直连，往返延迟约 1 ms。</sub>

</div>

---

Extraspace 会让你的 Android 平板直接作为一块真正的显示器出现在 GNOME **设置 → 显示器**中。它不是屏幕共享窗口，也不是 VNC 会话——而是一个你可以拖入窗口、自由排列位置、并拥有独立工作区的真实输出。在平板上触摸操作，光标与手势就会精准落在这块屏幕上。

同时，它还能把平板摄像头反向传回电脑，在 Linux 下映射为标准网络摄像头，Firefox、Zoom、OBS、Cheese 等任何应用都能自动识别使用。

默认情况下一切都通过 **USB 数据线**传输——无需网络、无需云服务、无需账号；当你希望拔掉数据线时，也可以开启可选的**局域网 TCP 回退**（实验性功能）。

```
┌──────────────────────────┐    USB（默认）      ┌────────────────────────┐
│  GNOME / Wayland         │ 或局域网 TCP（可选）│  Android 平板          │
│                          │◄───────────────────►│                        │
│  ┌────────┐  ┌────────┐  │                     │   ┌────────────────┐   │
│  │  DP-3  │  │ HDMI-1 │  │                     │   │   Meta-0       │   │
│  └────────┘  └────────┘  │                     │   │  "Virtual      │   │
│  ┌────────────────────┐  │                     │   │   remote       │   │
│  │      Meta-0        │──┼───── 画面推流 ──────┼──►│   monitor"     │   │
│  │    （平板屏幕）    │◄─┼───── 多点触控 ──────┼───│                │   │
│  └────────────────────┘  │◄──── 电源协同 ─────►│   └────────────────┘   │
│  /dev/video10 ◄──────────┼───── 摄像头流 ──────┼───  平板摄像头         │
└──────────────────────────┘                     └────────────────────────┘
```

## 为什么做这个项目

Linux 上大多数“平板当副屏”的工具要么只能镜像已有显示器，要么依赖 X11，要么通过 Wi-Fi 传输画面并承受无线延迟。而在 GNOME Wayland 下，过去想要创建一个*全新的虚拟显示器*，往往意味着折腾 DisplayLink 驱动或 EVDI 内核模块。

事实上，mutter 本身就已经具备这套能力：`org.gnome.Mutter.ScreenCast` 的 `RecordVirtual` 方法可以创建一块不依赖物理硬件的虚拟显示器，而 `org.gnome.Mutter.RemoteDesktop` 则能注入*相对于该视频流坐标系*的触控事件——无需任何几何换算，触控输入就能精准落在对应显示器上。Extraspace 正是围绕这两个原生 API 打造的纯正 GNOME 应用。

## 当前状态

以下所有功能均已在真实硬件上完成端到端实测——运行 GNOME Shell 50.3 的主机通过 USB 驱动 Telekom T Tablet（Wingtech，Android 15）。

| 模块 | 状态 |
|---|---|
| 虚拟显示器创建与销毁 | **可用** — 默认按平板原生 1:1 面板分辨率与物理屏幕并列显示 |
| 显示器排列位置记忆 | **可用** — 自动保存并恢复贴靠边、偏移量、旋转方向与缩放 |
| 桌面采集 → H.264 编码 | **可用** — 优先使用 VA-API GPU 硬件编码（`vah264enc` / `vah264lpenc`），自动回退 `x264enc` / `openh264enc` |
| USB 传输、握手与 APK 自动推送升级 | **可用** |
| 局域网 TCP 回退与 UDP 自动发现 | **实验性** — 手动开启后，在拔掉 USB 时自动回退无线局域网连接 |
| 平板端解码与渲染 | **可用** — 零重排 `MediaCodec` + SPS VUI 实时改写 + RFI 丢帧恢复 |
| 平板多点触控 → 虚拟显示器输入 | **可用** — 坐标精确映射（支持随时开关） |
| 自适应码率控制 | **可用** — 解码队列稳定为 0，USB RTT ~1 ms，渐进式帧内刷新 |
| 平板摄像头 → `/dev/video10` | **可用** — 1920×1080，兼容所有 V4L2 应用（支持 VA-API 硬件解码） |
| 锁屏与休眠电源协同 | **可用** — 主机锁屏/休眠时暂停采集并让平板同步休眠，解锁自动唤醒 |
| 系统托盘与后台常驻 | **可用** — 原生 `StatusNotifierItem` 托盘图标 + `--tray` 静默启动 |
| 多语言界面（i18n） | **可用** — 简体中文、繁體中文、English、日本語（无需重启实时切换） |
| 键盘透传、压感手写笔、音频转发 | 尚未开始 — 参见[路线图](#路线图) |

实测指标：启动后首帧耗时 **47 ms**，USB 往返延迟 **~1 ms**，解码器输入队列常驻为 **0**。

项目目前处于 v0.1 阶段，正在持续打磨完善。来自不同平板型号与 GNOME 版本的测试反馈是对项目最有价值的帮助。

### 无平板环境下的本地验证

除平板侧 `MediaCodec` 硬解外，主机端整条流水线都可以在单台电脑上完整跑通，没有 Android 设备也能参与开发调试。

**使用模拟平板验证完整主机端流水线：**

```console
$ cargo run -p xs-core --example fake_tablet
simulated tablet listening on 27183/27184/27185/27186
  [tablet] sent Hello (2000x1200)
  [host] Creating the display…
  [host] streaming 2000x1200 via VA-API H.264 (hardware)
  adapting bitrate new_kbps=7393
  adapting bitrate new_kbps=8393

--- simulated tablet results ---
  first video frame   152 ms after start
  video frames        57
  keyframes           3
  pings answered      20
  touch events sent   21

  PASS
```

该测试涵盖会话编排、握手协议、虚拟显示器创建、PipeWire 采集、H.264 编码、真实 Socket 分帧传输、向混成器注入触控事件，以及自适应码率控制器根据健康度上探码率的全过程（不包含 MediaCodec 解码及 USB 物理层）。

**单独验证画面采集与编码，输出文件供检查：**

```console
$ cargo run -p xs-video --example capture_test
```

程序会将录制的码流写入 `/tmp/extraspace-capture.h264`——可用 `ffprobe` 确认 2000×1200 H.264 流信息，并用 `ffmpeg -i … -f null -` 验证每一帧均可无错解码。

如果使用过程中遇到问题，非常欢迎提交附带 `RUST_LOG=debug` 日志输出的 Issue。

## 系统要求

- **运行在 Wayland 上的 GNOME 46 及以上版本。** 由于依赖 mutter 专有的 D-Bus 接口，本项目无法移植到 KDE、Sway 等其他混成器。GNOME 50+ 支持直接通过 D-Bus 锁定虚拟显示器模式（GNOME 46–49 则通过 PipeWire caps 协商固定分辨率）。
- **Android 11+** 平板电脑（API 30，支持 `MediaCodec` 低延迟解码；对于不支持 `KEY_LOW_LATENCY` 的 OMX 解码器，也会通过零重排 SPS VUI 改写兼容）。
- 一根支持数据传输的 **USB 数据线**，并在平板上开启 USB 调试（首次安装配套 APK 后，若开启实验性 TCP 回退，也可在同一 Wi-Fi / 局域网下无线连接）。
- 任意显卡。当存在支持码率控制的 VA-API 驱动（AMD / Intel 上的 `gst-plugin-va`：`vah264enc`、`vah264lpenc`、`vah264dec`）时会自动启用 GPU 硬件编码与摄像头硬件解码；否则自动回退至 CPU 编码（`x264enc` 或 `openh264enc`），约占用一个 CPU 核心。

## 快速上手

只需首次配置四步，之后每次插上数据线、打开应用即可即插即用。

### 1. 在平板上开启 USB 调试

这是最容易遗漏的一步，也是大多数首次连接失败的原因。

1. 打开平板 **设置 → 关于平板电脑** → 连续点击 **版本号** 七次。
2. 进入 **设置 → 系统 → 开发者选项** → 开启 **USB 调试**。
3. 插上 USB 数据线，在平板弹出的 *允许 USB 调试吗？* 对话框中勾选 **一律允许使用这台计算机进行调试**，并点击 **允许**。

即便忘了第 3 步，Extraspace 也会明确指出未授权的设备名称，而不会抛出晦涩的报错。

> 市面上相当一部分 USB 线是“仅充电线”，内部没有数据线芯。如果平板显示正在充电但电脑始终检测不到设备，请优先换一根确认支持数据传输的线材。

### 2. 配置电脑环境

```bash
git clone https://github.com/Tymonoman/extraspace
cd extraspace
./scripts/setup.sh
```

这是唯一需要 `sudo` 权限的步骤：它会自动安装所需的 GStreamer 与 GTK 软件包，创建重启后依然持久生效的 `/dev/video10` 虚拟摄像头设备，并检查平板连接状态。如果你想先查看脚本将执行哪些检查而不做任何修改，可以先运行无需特权的 `./scripts/setup.sh --check`。

### 3. 将配套应用自动安装到平板

从 [Releases 页面](https://github.com/Tymonoman/extraspace/releases)下载 `extraspace.apk`，首次启动时指定一次路径：

```bash
EXTRASPACE_APK=~/Downloads/extraspace.apk cargo run --release
```

主机端会通过 USB 自动完成 APK 安装——全程无需手动操作平板。此后每次通过 USB 连接时，主机都会自动检查平板端版本号并在后台静默升级，确保两端协议始终一致，后续运行不再需要指定环境变量：

```bash
cargo build --release
./target/release/extraspace
```

### 4. 添加到桌面应用列表（可选）

推荐执行：

```bash
./scripts/install.sh
```

该脚本会将可执行文件、应用图标与桌面入口安装到 `~/.local` 下，使 Extraspace 出现在 GNOME 应用网格中，并可在任意终端直接输入 `extraspace` 启动。全程无需 root 权限，也不会改动任何系统目录；如需卸载，运行 `./scripts/install.sh --uninstall` 即可干净移除。

### 5. 开始使用

打开 Extraspace 并开启 **扩展显示**。约一秒钟内平板就会切换为你的桌面画面，同时 GNOME **设置 → 显示器**中会出现一块新显示器，你可以像排列普通物理屏幕一样自由拖动它的位置。

## 功能与设置说明

Extraspace 顶部采用双标签页设计：**扩展屏**（连接状态、推流控制与实时统计）与 **设置**（即使尚未插入平板也可随时访问，快捷键 `Ctrl+,`）。

### “扩展屏”标签页

| 选项 | 作用说明 |
|---|---|
| **扩展显示** | 开启或停止向平板推流桌面画面。 |
| **显示模式** | *扩展* 会新增一块独立虚拟显示器；*镜像* 会复制现有物理屏幕画面。 |
| **缩放比例** | 虚拟显示器逻辑缩放（`1×`、`1.25×`、`1.5×`、`1.75×`、`2×`），详见下文。 |
| **平板摄像头** | 将平板摄像头画面实时注入 `/dev/video10`。 |
| **实时统计** | 实时展示当前传输方式（`USB` 或 `TCP`）、分辨率、码率、帧率、往返延迟与当前编码器。 |

启用摄像头后，Firefox、Zoom、OBS、Cheese 等所有支持标准网络摄像头的应用都会看到名为 **“Extraspace Tablet Camera”** 的设备。它仅在摄像头推流实际运行时才向应用暴露，平时不会污染你的摄像头选择列表。

### “设置”标签页

| 选项 | 作用说明 |
|---|---|
| **记忆虚拟显示器位置** | 自动记录你在 GNOME **设置 → 显示器**中为虚拟显示器调整的相对贴靠边、偏移量与旋转方向，下次重连时无缝自动恢复。 |
| **平板触控输入** | 控制是否将平板上的多点触控转发至电脑桌面。若只想把平板当作纯展示参考屏防误触，可随时关闭。 |
| **平板自动休眠** | 电脑锁屏或挂起休眠时自动暂停编码管线并让平板同步熄屏休眠；电脑解锁时自动唤醒平板恢复显示。 |
| **启用 TCP 传输画面（实验性）** | 默认关闭。开启后依然优先使用 USB；在 USB 连接期间或通过局域网 UDP 广播自动学习平板 IP（也可手动填写平板等待界面显示的 IP），仅当拔掉 USB 线不可用时自动回退至局域网 TCP（端口 `27183–27186`）。 |
| **界面语言** | 无需重启即可实时切换主窗口与系统托盘菜单语言：*跟随系统*、*English*、*简体中文*、*繁體中文*、*日本語*（Android 端应用同样内置对应多语言翻译）。 |
| **常驻系统托盘** | 当桌面装有支持 `StatusNotifierWatcher` 的托盘插件（如 AppIndicator）时，关闭窗口会隐藏到系统托盘并在后台继续推流。左键点击托盘图标可显示/隐藏主窗口，中键点击（或通过右键菜单）可快速连接/断开。支持通过 `extraspace --tray`（或 `--minimized`）开机静默驻留托盘启动。 |

### 关于缩放比例

默认情况（`1×`）下，Extraspace 会直接按照平板面板上报的原生像素分辨率创建虚拟显示器，获得点对点最锐利的显示效果。如果在高分小尺寸平板上觉得文字偏小，调高缩放比例会创建一块像素更小的虚拟显示器并交由平板放大显示：

| 缩放比例 | 创建的显示器分辨率（以 2000×1200 平板为例） | 显示效果 |
|---|---|---|
| **1×**（默认） | 2000 × 1200 | 原生 1:1 点对点分辨率，文字锐利清晰 |
| 1.25× | 1600 × 960 | 界面适度放大，依然清晰 |
| 1.5× | 1332 × 800 | 界面更大，边缘略微柔和 |
| 1.75× | 1142 × 686 | 大号界面 |
| 2× | 1000 × 600 | 大号文字，明显偏柔和 |

由于需要编码的像素更少，更高的缩放比例也会进一步降低带宽与编码开销。

## 工作原理

核心难点在于 mutter D-Bus 会话的建立顺序——这一点仅看接口 XML 定义并不直观，经过反复试验才梳理清楚：

1. 调用 `RemoteDesktop.CreateSession()` → 读取返回的 `SessionId`。
2. 调用 `ScreenCast.CreateSession({"remote-desktop-session-id": id})`。**将两个会话绑定在一起，注入的触控输入才能自动映射到对应的虚拟显示器上。**
3. 调用 `ScreenCast.Session.RecordVirtual({ modes, is-platform, cursor-mode })`：
   - `is-platform: true` 使其成为真正的桌面显示器，而非普通共享画布。
   - `modes` 锁定精确分辨率，防止 PipeWire 动态重协商改变尺寸。
4. **必须在启动会话之前**订阅 `PipeWireStreamAdded` 信号，否则会错过流创建通知。
5. 调用 `RemoteDesktop.Session.Start()` —— *而不是* `ScreenCast.Session.Start()`（对于已绑定的会话，直接调用后者会被 mutter 拒绝并报错 *"Must be started from remote desktop session"*）。销毁流程与之对称。

拿到 PipeWire 节点后，主机端运行零重排 GStreamer 编码流水线。当存在 VA-API 硬件加速时：

```
pipewiresrc → videorate → vapostproc (VAMemory NV12) → vah264enc → h264parse → appsink → USB / TCP
```

无 VA-API 时自动切换为 CPU 流水线：

```
pipewiresrc → videorate → videoconvert → videoscale → x264enc / openh264enc → h264parse → appsink → USB / TCP
```

关键帧在发往网络前会实时改写 H.264 SPS VUI 参数（`max_num_reorder_frames = 0`、`max_dec_frame_buffering = 1`），使 Android `MediaCodec` 无需重排缓冲即可立即输出解码帧——即使在不支持 `KEY_LOW_LATENCY` 的老款 OMX 解码器上也能保持极低延迟。配合滚动帧内刷新（Intra Refresh）与客户端**参考帧失效（RFI）**反馈机制，平时无需频繁插入体积巨大的全屏 IDR 关键帧，一旦发生丢帧或覆盖也能在一个往返时间内迅速恢复。

底层同时建立四条独立流通道（`control`、`video`、`camera`、`power`），避免高码率视频流对多点触控事件（`NotifyTouchDown/Motion/Up`）或锁屏/休眠电源信号（`systemd-logind` + `org.gnome.ScreenSaver`）造成队头阻塞。此外，由于 mutter 每次重建 `RecordVirtual` 显示器都会分配全新的序列号导致 GNOME 无法记住位置，Extraspace 会监听 `org.gnome.Mutter.DisplayConfig` 并在重连时自动还原显示器贴靠关系与旋转状态。

### 开发踩坑记录

把耗费大量时间排查的细节记录在此，供后来者少走弯路：

- **`vulkanh264enc` 会静默无视码率设置。** 它虽然声明支持 CBR 并接受 `bitrate` 属性，但在 5、15、40 Mbit/s 下输出的字节流完全一模一样，无法用于自适应推流。因此 Extraspace 不使用它，而是优先选用真正遵守 CBR/VBR 的 `gst-plugin-va`（`vah264enc` / `vah264lpenc`）。
- **Fedora 移除了 GStreamer `nvcodec` 插件中的 NVENC。** 系统里只注册了 CUDA 工具元素，没有 `nvh264enc`，安装 `plugins-freeworld` 也不会补齐。不过 `x264enc` 在 `veryfast` 预设下于中端 CPU 上编码 2000×1200 可达 ~168 fps，是 60 fps 需求的 2.8 倍，因此实际影响很小。
- **`vah264enc`、`vah264lpenc` 与 `x264enc` 的码率单位是 kbit/s，而 `openh264enc` 是 bit/s。** 稍不留神就会差出 1000 倍，因此单位换算被严格收口在唯一一个函数里。
- **USB 2.0 远不是瓶颈。** 未压缩的 2000×1200@60 原始画面需要约 550 MB/s，远超 USB 2.0 High Speed 约 30 MB/s 的实际吞吐；但 15 Mbit/s 的 H.264 码流每秒不到 2 MB，仍有约 15 倍的带宽余量。
- **`adb forward` 会接受指向空端口的连接。** 无论设备端是否有进程在监听，adb 都会先在*本地*成功 `accept()` TCP 连接，等远端打开失败后再立刻关闭连接。因此即便平板端应用尚未启动，`connect()` 第一次尝试也总是成功，几毫秒后才在握手阶段表现为莫名其妙的 EOF。只针对 `ConnectionRefused` 重试毫无作用，唯一可靠的就绪信号是实际读到握手字节。
- **半关闭单向流会直接杀死整条 adb 通道。** Tokio 的 `OwnedWriteHalf` 在析构时会调用 `shutdown(Write)`，而 adb 转发器只要检测到任意方向关闭就会直接销毁整条设备侧 Unix Socket。把单向读取的流 `split()` 后丢弃写半部会导致对端下一次写入直接收到 `EPIPE`，因此单向流在这里绝不拆分。
- **只在收到输入帧时排空 `MediaCodec` 会吞掉最后一帧。** Mutter 仅在桌面画面发生变化（damage）时才输出新帧，静止桌面可能连续数秒没有任何输入；如果把输出排空逻辑绑在输入循环里，停下操作前的最后一帧就会一直卡在解码器里无法上屏，同时还会导致队列深度统计卡在 6–8，把自适应码率一路压到最低。独立排空线程同时解决了这两个问题。
- **“60 fps”是上限而非恒定速率。** 由于 mutter 只在画面变化时发帧，静止桌面的实际帧率约为 **11 fps**、码率不到 1 Mbit/s——这正是桌面副屏理想的行为（静止时几乎零开销），但会让所有按“帧数”推算时间的逻辑失效。编码器的 GOP 以帧为单位，如果只靠固定周期关键帧，平板重连到静止桌面时可能要黑屏等待数秒。因此 Extraspace 在每次连接建立以及收到平板端 RFI 请求时都会立即强制生成 IDR 关键帧，兼顾秒开画面与平稳码率。

## 常见问题排查

**显示“未检测到平板（No tablet found）”** — 在终端检查 `adb devices`。若列表为空，数据线很可能是仅充电线；若状态显示 `unauthorized`，请解锁平板并在弹窗中点击允许调试。如果你开启了实验性 TCP 回退，请确保平板端 Extraspace 处于打开等待状态且与电脑连接同一 Wi-Fi（或在 **设置** 中填入平板等待界面显示的 IP 地址）。

**报错“no usable H.264 encoder”** — 运行 `./scripts/setup.sh`，或手动安装 `gstreamer1-plugins-bad-free`（提供 `vah264enc`）、`gstreamer1-plugins-ugly`（提供 `x264enc`）或 `gstreamer1-plugin-openh264`。

**找不到虚拟摄像头** — 运行 `./scripts/setup.sh` 创建 `/dev/video10`。注意配置中的 `exclusive_caps=1` 是有意设计的：没有画面写入时设备会对浏览器与会议软件隐藏，只有在开启“平板摄像头”并开始推流后才会出现在设备列表中。

**平板黑屏** — 运行 `adb logcat -s extraspace` 查看平板日志。若两端协议版本不匹配，主机与平板两侧都会给出明确报错。

## 路线图

- [x] VA-API GPU 硬件编码（`vah264enc` / `vah264lpenc`）与摄像头硬件解码（`vah264dec`）
- [x] 虚拟显示器跨会话排列位置与旋转方向记忆
- [x] 主机与平板双向锁屏/休眠电源同步
- [x] 系统托盘后台常驻与多语言界面实时切换（简中 / 繁中 / EN / 日本語）
- [x] 实验性局域网 Wi-Fi / TCP 回退传输与 UDP 自动发现
- [ ] 键盘输入透传（`NotifyKeyboardKeycode` — 底层通道已就绪）
- [ ] 支持主动式电容笔压感与倾斜（Stylus）
- [ ] 将电脑音频转发至平板扬声器
- [ ] 将平板麦克风映射为 PipeWire 音频源
- [ ] 摄像头进阶控制：点击对焦、闪光灯补光、变焦
- [ ] 实时跟随平板横竖屏旋转

## 开发指南

```bash
cargo test                                          # 运行单元测试（无需硬件）
cargo run -p xs-mutter --example virtual_monitor    # 创建一块持续 5 秒的虚拟显示器
RUST_LOG=debug cargo run                            # 输出详细调试日志启动
cd android && ./gradlew assembleRelease             # 构建 Android 端配套 APK
```

| Crate | 职责说明 |
|---|---|
| `xs-proto` | 主机端与 Kotlin 端共享的二进制通信协议（`control`、`video`、`camera`、`power`） |
| `xs-mutter` | 通过 D-Bus 管理虚拟显示器、`DisplayConfig` 布局持久化与输入事件注入 |
| `xs-video` | PipeWire 画面采集 → VA-API / 软件 H.264 编码与零重排 SPS VUI 改写 |
| `xs-transport` | USB（`adb`）与实验性局域网 TCP 传输、UDP 自动发现、分帧 Socket |
| `xs-camera` | H.264 视频流解码（VA-API 或软解）并写入 `/dev/video10` |
| `xs-core` | 会话状态机编排、自适应码率控制、RFI 丢帧恢复、锁屏/休眠电源协同 |
| `xs-ui` | GTK4 / libadwaita 桌面界面、`StatusNotifierItem` 系统托盘、实时多语言（i18n） |

整个工作区只有 `xs-mutter` 会接触 mutter 的私有 D-Bus API；如果未来 GNOME 版本调整了接口，需要适配的改动也被严格隔离在这一个 crate 内。

## 参与贡献

非常欢迎提交 Issue 与 Pull Request！目前对项目帮助最大的是在更多型号的平板电脑与不同 GNOME 版本上进行实机测试——反馈时请附上你的 GNOME 版本、Linux 发行版以及平板型号（可直接附上 `./scripts/setup.sh --check` 的输出）。

## 开源许可

本项目基于 [GPL-3.0-or-later](LICENSE) 许可证开源。

主力软件编码器 x264 本身采用 GPL 许可，因此分发二进制文件无论如何都会继承 GPL 义务；将整个项目统一为 GPLv3 可以让授权关系保持清晰明确。
