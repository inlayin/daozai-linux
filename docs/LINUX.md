# 在 Linux 上运行

岛仔原本是 Windows 桌面程序，Linux 版从同一份代码编译而来：界面、页面、插件、待办、
天气、蓝牙、媒体播报都是同一套实现，平台差异集中在几个 `src/*_linux.rs` 里。

目前在 **deepin 25（X11 会话，双屏 1920×1200 + 1920×1080）** 上实测通过；
Wayland 会话下优先走 XWayland，原生 Wayland 的边界见「已知缺口」。

## 安装

### deb 包（推荐）

```sh
sudo dpkg -i daozai_<版本>_amd64.deb
sudo apt-get -f install    # 缺依赖时补上
```

安装后菜单里出现「岛仔」，也可以直接执行 `daozai`。deb 声明了运行所需的 X11、OpenGL、
字体与音频工具依赖，卸载时自动清理图标缓存。

### 免安装包

```sh
tar xzf daozai-<版本>-linux-x86_64.tar.gz -C /opt/daozai
/opt/daozai/usr/bin/daozai
```

## 构建与打包

```sh
cargo build --release --bin daozai
./scripts/package-linux.sh            # 构建 + 打包
./scripts/package-linux.sh --skip-build   # 用已有产物直接打包
```

产物在 `dist/`：`daozai_<版本>_amd64.deb` 与 `daozai-<版本>-linux-x86_64.tar.gz`。
打包只需要 `dpkg-deb` 和 ImageMagick 的 `convert`，deepin 默认都有。

## 与 Windows 版的差异

| 能力 | Linux 实现 | 备注 |
| --- | --- | --- |
| 岛外点击穿透 | X11 SHAPE 的 `ShapeInput` | 等价于 Windows 的分层窗口裁剪，只影响事件投递 |
| 悬停唤醒 | `XQueryPointer` 全局取指针 | 穿透后 egui 收不到鼠标事件，必须自己问 X 服务器 |
| 常驻最上层 | `_NET_WM_STATE_ABOVE` + 定期重申 | dde-kwin 会丢弃窗口映射之前发出的置顶请求 |
| 屏幕划分 / 顶部栏避让 | RandR `GetMonitors` + EWMH strut | 输出名（`eDP-1`）作为显示器标识，参数持久化后仍能对上 |
| 全屏时隐藏 | 扫描 `_NET_WM_STATE_FULLSCREEN` | 命中后真的 unmap 窗口，把合成层也让出来 |
| 系统状态 HUD | wpctl / pactl、`/proc/net/route`、XKB led_mask | 音量、网络、锁定键、电源 |
| 输入法切换提示 | fcitx5 的 D-Bus 控制器 | 中 / 英 / 日 / 韩，随切换即时提示 |
| 消息提醒 | EWMH 的 `_NET_WM_STATE_DEMANDS_ATTENTION` | 任务栏闪烁在 X11 里的等价物；点图标发 `_NET_ACTIVE_WINDOW` 把窗口提到前台 |
| Wayland 会话 | 同时编入 x11 与 wayland 后端，会话里优先走 XWayland | 见下方缺口，原生 Wayland 的能力边界写在那里 |
| 毛玻璃背景取样 | 根窗口 `GetImage` 逐点读 | 岛外取 7 点估计身后明暗，决定玻璃着色深浅 |
| 设置窗口位置恢复 | 与岛体同一份 RandR + strut 数据 | 插拔屏幕、换缩放后仍贴合可用区域，主屏优先 |
| 性能采样 | `/proc/stat`、`/proc/meminfo`、`/proc/diskstats`、hwmon、RAPL | 接口与 Windows 版同形，性能页共用一套 UI |
| 显卡占用率 | amdgpu 读 `gpu_busy_percent`；i915 / xe 用 RC6 驻留时间反推 | 口径是「引擎忙的时间占比」，轻载时比 Windows 略低 |
| 媒体播报 | MPRIS（D-Bus） | 歌名、歌手、进度、播放控制 |
| 蓝牙 | BlueZ（D-Bus） | 设备、电量、连接状态 |
| 托盘 | StatusNotifierItem（D-Bus） | 需要面板支持 SNI（deepin 自带） |
| 剪贴板历史 | X11 选择区 | 没有历史协议，靠进程内记录 |
| 系统通知 | `notify-send` | 由通知中心展示 |
| 开机自启 | `~/.config/autostart/daozai.desktop` | 与桌面环境的标准做法一致 |
| 单实例 | D-Bus 名字 `org.daozai.Island` | 第二个进程会把已有窗口叫出来；持有者挂死时自动清场重抢（见下） |
| 配置目录 | `$XDG_CONFIG_HOME/daozai`（默认 `~/.config/daozai`） | 可用 `DAOZAI_DATA_DIR` 覆盖 |

XKB 指示灯的实际位序是 **bit0=CapsLock、bit1=NumLock、bit2=ScrollLock**，与一些
旧文档里写的「bit0=ScrollLock」相反，照后者读会把大小写锁当成滚动锁。

## 已知缺口

- **显卡占用率的精度**：i915 / xe 不暴露引擎忙时间，只能拿 RC6 省电驻留时间反推
  （`1 − ΔRC6/Δ时间`），轻载时读数会偏低；amdgpu 有 `gpu_busy_percent`，是真正的
  占用率。NVIDIA 私有驱动需要 `nvidia-smi`，本机没有硬件可验，暂未实现。
- **显卡显存与温度**：核显没有专用显存，`mem_info_vram_*` 也只有 amdgpu 才有；
  i915 的 GEM 用量在 debugfs 里、普通用户读不到，所以「专用显存」「共享显存」
  这两行在 Intel 核显上显示「—」。显卡温度同理（核显没有独立传感器）。
- **消息提醒只覆盖 X11 / XWayland 上的客户端**：`_NET_WM_STATE_DEMANDS_ATTENTION` 是
  X11 的窗口属性，Wayland 原生窗口没有 X 窗口号，读不到。另外它只在客户端主动「请求
  注意」时出现——把微信设成静默通知、或者客户端自己关掉了任务栏闪烁，就不会提醒。
  从协议上说这是同一条信号，不是没接。
- **输入法**：只接了 fcitx5。用 ibus 或纯 XKB 布局切换的桌面不会提示——XKB 的 group
  切换是键盘布局，和中文输入法的「中/英」不是一回事，混在一起会误报。
- **Wayland 原生后端**：两个后端都编进去了，会话里优先走 XWayland（探测到它连得上
  就摘掉 `WAYLAND_DISPLAY`）。XWayland 可用时全部能力都在，因为点击穿透、岛体定位、
  背景取样本来就是 X11 语义。
  只有 XWayland 不可用、退回原生 Wayland 时有这几处降级，原因是 winit 不把
  `wl_surface` 暴露给应用：拿不到它就没法设 input region，也没有 layer-shell 可以贴顶。
  - 岛体位置由合成器决定（居中），不能贴屏幕顶部；
  - 透明区域会吃掉点击，点击穿透失效；
  - 玻璃皮肤拿不到背景亮度，退回默认不透明度；
  - 剪贴板历史、显示器布局同样依赖 X11，一并退化为默认行为。
  原生 Wayland 下窗口本身能正常显示和交互，`xdg_toplevel` 与帧提交都实测过。

## 排错

渲染问题先看是不是抓图方式造成的：X11 窗口没有后备存储，`import -window <窗口>`
在窗口刚改过尺寸时会拍到空白或旧帧，验证画面一律用整屏抓取再裁剪：

```sh
import -window root -crop 1920x140+0+0 +repage /tmp/island.png
```

窗口属性、输入区域、显示器划分都可以直接用 X 工具核对：

```sh
xprop -id <窗口 id> _NET_WM_STATE WM_CLASS
xwininfo -id <窗口 id> | head -20
xrandr --listmonitors
```

### 托盘点了没反应

先分清是哪一层的问题：

- **图标在、菜单也在，但左键和菜单点击都没反应**：名字被一个挂死的旧实例扣着。
  它的 D-Bus 连接没断，`org.daozai.Island` 和托盘注册都在，面板还能照着缓存的
  布局画菜单，可它的界面线程已经不跑了——`Activate`、菜单 `Event` 全部石沉大海。
  0.6.74 起有自愈：新实例抢名失败后会探活（两次、各 1.2 秒），无应答且 `/proc`
  里核对到进程名还是岛仔，就 `kill -9` 清场再抢名。在这之前只能手动结束旧进程。
- **菜单能弹出但个别项不生效**：用 gdbus 直接发事件对照，能答就是界面线程的
  问题，不能答回到上一条。
- **图标干脆不出现**：面板不支持 SNI，或岛仔启动时 `org.daozai.Island` 没抢到
  且探活失败。`busctl --user` 看 `org.kde.StatusNotifierWatcher` 的
  `RegisteredStatusNotifierItems` 里有没有 `org.daozai.Island/StatusNotifierItem`。

```sh
# 探活：挂死的实例连 Ping 都不答
timeout 3 gdbus call --session --dest org.daozai.Island --object-path /Island \
  --method org.daozai.Island.Ping
```
