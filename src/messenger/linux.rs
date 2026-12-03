//! Linux 上的消息提醒：读 EWMH 的「请求注意」状态。
//!
//! Windows 版靠任务栏按钮闪烁（`TaskbarSource` 子类化任务栏），Linux 上没有任务栏
//! 这一层，但 EWMH 把同一件事标准化成了窗口属性：客户端收到消息时给自己加
//! `_NET_WM_STATE_DEMANDS_ATTENTION`，任务栏 / 停靠栏据此高亮。读这个属性等于读
//! 「这个窗口有话要说」，语义与 Windows 的任务栏闪烁对齐。
//!
//! 三点与 Windows 不同，都在代码里写明了：
//! - 没有任务栏图标这一层，窗口本身就是单位，`Unread.window` 直接是顶层窗口号。
//! - 属性不会因为用户看了消息自动消失（很多客户端直到窗口被激活才撤掉），所以按
//!   `(客户端, 窗口)` 去重：属性在就只提醒一次，属性撤掉后才允许下一次。
//! - 只覆盖 X11 / XWayland 上的客户端。Wayland 原生窗口没有 X 窗口号，读不到；
//!   这是协议边界，不是没做完。
//!
//! 连接与事件循环放在一条后台线程里：X 的属性通知只能长连接等，不能像 `/proc` 那样
//! 每次采样重开。线程用 `poll_for_event` + 200ms 节拍，退出时随进程结束。

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::Duration;

use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    MapState, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::{Messenger, OpenError, Target, Unread};
use crate::model::Settings;

/// 后台线程报给界面的信号。前台窗口用 `Option` 包着，是因为「切到浏览器」也是
/// 一次状态变化，必须让界面把记住的前台客户端清掉，否则回到岛上看不出区别。
enum Signal {
    Unread(Unread),
    Foreground(Option<(Messenger, u32)>),
    /// 客户端自己把「请求注意」撤了：等价于 Windows 上任务栏停止闪烁，
    /// 说明用户已经看过这条消息。
    Cleared(Unread),
}

pub enum TaskbarEvent {
    Status(Messenger, String),
    Message(Unread, Option<Target>),
    /// 归到 toast 通道的客户端（目前是 QQ）。Windows 上它由系统通知中心送来，
    /// Linux 上没有可旁观的通知总线，就用「请求注意」的时机代替，交给同一个入口。
    Toast(Unread),
}

/// X 上要反复用的几个原子。`root` 一起存着，省得每处都传屏幕号。
struct Atoms {
    root: Window,
    client_list: Atom,
    wm_state: Atom,
    demands_attention: Atom,
    active_window: Atom,
    wm_pid: Atom,
}

impl Atoms {
    fn new(conn: &RustConnection, root: Window) -> Option<Self> {
        let atom = |name: &[u8]| -> Option<Atom> {
            conn.intern_atom(false, name).ok()?.reply().ok().map(|reply| reply.atom)
        };
        Some(Self {
            root,
            client_list: atom(b"_NET_CLIENT_LIST")?,
            wm_state: atom(b"_NET_WM_STATE")?,
            demands_attention: atom(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
            active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            wm_pid: atom(b"_NET_WM_PID")?,
        })
    }
}

pub struct Runtime {
    rx: Option<Receiver<Signal>>,
    seen: Vec<Unread>,
    /// 客户端自己撤掉「请求注意」的账号，等界面下一帧取走。
    cleared: Vec<Unread>,
    foreground: Option<(Messenger, u32)>,
    /// 上一次排空信号时前台有没有真的变过。界面只在这之后清一次未读，
    /// 否则「停在该客户端」会把它后续到达的新消息直接吃掉。
    fresh_foreground: bool,
}

impl Default for Runtime {
    fn default() -> Self {
        // 纯 Wayland 会话没有 DISPLAY，起线程只会白转，直接不启动。
        let rx = std::env::var_os("DISPLAY")
            .filter(|value| !value.is_empty())
            .and_then(|_| {
                let (tx, rx) = channel();
                std::thread::Builder::new()
                    .name("messenger-x11".into())
                    .spawn(move || watch(tx))
                    .ok()?;
                Some(rx)
            });
        Self { rx, seen: Vec::new(), cleared: Vec::new(), foreground: None, fresh_foreground: false }
    }
}

impl Runtime {
    pub fn poll_taskbar(&mut self, _settings: &Settings) -> Vec<TaskbarEvent> {
        let mut events = Vec::new();
        let Some(rx) = &self.rx else { return events };
        loop {
            match rx.try_recv() {
                // 客户端归哪条通道由它自己的 adapter 决定，这里只做搬运：任务栏类
                // 走岛上的未读徽标，toast 类走通知入口，两边语义与 Windows 一致。
                Ok(Signal::Unread(unread)) => events.push(match unread.source.adapter().capture {
                    super::Capture::Taskbar => TaskbarEvent::Message(unread, None),
                    super::Capture::SystemToast => TaskbarEvent::Toast(unread),
                }),
                Ok(Signal::Foreground(current)) => {
                    if current != self.foreground {
                        self.foreground = current;
                        self.fresh_foreground = true;
                    }
                }
                Ok(Signal::Cleared(unread)) => self.cleared.push(unread),
                Err(TryRecvError::Empty) => break,
                // 线程已经退出（没有 X、或者连接断了）：关掉通道，不再空转。
                Err(TryRecvError::Disconnected) => {
                    self.rx = None;
                    break;
                }
            }
        }
        events
    }

    /// 当前前台的消息客户端。只有检测到切换后的第一次调用会给出结果——语义与
    /// Windows 的 `foreground_changed` 一致：切过去看过了，才算「已读」。
    pub fn foreground(&mut self, sources: &[Messenger]) -> Option<(Messenger, u32)> {
        if !self.fresh_foreground {
            return None;
        }
        self.fresh_foreground = false;
        self.foreground.filter(|(client, _)| sources.contains(client))
    }

    pub fn register_taskbar(&mut self, unread: Unread, _target: Option<Target>) -> Option<Unread> {
        if self.seen.iter().any(|old| old.source == unread.source && old.pid == unread.pid) {
            return None;
        }
        self.seen.push(unread);
        Some(unread)
    }

    pub fn viewed_client(&mut self, client: Messenger, pid: u32) {
        self.seen.retain(|unread| !unread.viewed_by(client, pid));
    }

    /// 客户端自己撤掉「请求注意」的账号。取走后界面把它们从岛上摘掉。
    pub fn take_cleared(&mut self) -> Vec<Unread> {
        std::mem::take(&mut self.cleared)
    }

    /// 进程没了就别再留着未读：Linux 上窗口销毁后属性无从撤销，靠这个兜底。
    pub fn exited(&mut self, unreads: &[Unread]) -> Vec<Unread> {
        let gone: Vec<Unread> = unreads
            .iter()
            .copied()
            .filter(|unread| unread.pid != 0 && !std::path::Path::new(&format!("/proc/{}", unread.pid)).exists())
            .collect();
        for unread in &gone {
            self.seen.retain(|old| !(old.source == unread.source && old.pid == unread.pid));
        }
        gone
    }

    /// 把窗口提到前台。X11 的做法是给根窗口发 `_NET_ACTIVE_WINDOW`，由窗口管理器
    /// 决定怎么响应；最小化的窗口先 map 一次，否则部分 WM 会直接忽略。
    pub fn activate(&self, unread: Unread) -> Result<(), OpenError> {
        let Ok(window) = u32::try_from(unread.window).map_err(|_| OpenError::Unidentified) else {
            return Err(OpenError::Unidentified);
        };
        let (conn, screen) = x11rb::connect(None).map_err(|_| OpenError::Unavailable)?;
        let root = conn.setup().roots.get(screen).map(|screen| screen.root).ok_or(OpenError::Unavailable)?;
        let atoms = Atoms::new(&conn, root).ok_or(OpenError::Unavailable)?;
        let attrs = conn
            .get_window_attributes(window)
            .map_err(|_| OpenError::Exited)?
            .reply()
            .map_err(|_| OpenError::Exited)?;
        if attrs.map_state == MapState::UNMAPPED {
            conn.map_window(window).map_err(|_| OpenError::Exited)?;
        }
        // source indication = 1（普通应用），timestamp 用 0 让 WM 自己取。
        let message = ClientMessageEvent::new(32, window, atoms.active_window, [1, 0, 0, 0, 0]);
        conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, message)
            .map_err(|_| OpenError::Unavailable)?;
        conn.flush().map_err(|_| OpenError::Unavailable)?;
        Ok(())
    }
}

fn watch(tx: Sender<Signal>) {
    let Ok((conn, screen)) = x11rb::connect(None) else { return };
    let Some(root) = conn.setup().roots.get(screen).map(|screen| screen.root) else { return };
    let Some(atoms) = Atoms::new(&conn, root) else { return };
    // 根窗口同时订阅两件事：客户端列表变化（有人开/关窗口）与自身属性变化
    // （`_NET_ACTIVE_WINDOW` 切换）。子结构通知负责补上新窗口。
    let mask = EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
    if conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask)).is_err() {
        return;
    }
    let mut watch = Watch::default();
    watch.rescan(&conn, &atoms, &tx);
    loop {
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => watch.handle(&conn, &atoms, &tx, event),
                Ok(None) => break,
                // 连接断了（X 退出或 Wayland 会话切换）：让界面把通道收掉。
                Err(_) => return,
            }
        }
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[derive(Default)]
struct Watch {
    /// 已经提醒过的窗口。属性撤掉才移除，允许下一次提醒；存整条未读是为了
    /// 窗口销毁时能报出账号，让界面把对应的一条摘掉。
    seen: HashMap<(Messenger, Window), Unread>,
    /// 已经订阅过属性变化的窗口，避免重复发请求。
    subscribed: HashSet<Window>,
}

impl Watch {
    fn rescan(&mut self, conn: &RustConnection, atoms: &Atoms, tx: &Sender<Signal>) {
        let Some(list) = client_list(conn, atoms) else { return };
        for window in &list {
            self.subscribe(conn, *window);
            self.evaluate(conn, atoms, tx, *window);
        }
        // 离开列表的窗口不再订阅；集合跟着收缩，否则长时间运行会涨。
        let live: HashSet<Window> = list.iter().copied().collect();
        self.subscribed.retain(|window| live.contains(window));
    }

    /// 只在这里发订阅请求，避免同一窗口重复设置事件掩码。
    fn subscribe(&mut self, conn: &RustConnection, window: Window) {
        if self.subscribed.insert(window) {
            let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
            let _ = conn.change_window_attributes(window, &mask);
        }
    }

    fn evaluate(&mut self, conn: &RustConnection, atoms: &Atoms, tx: &Sender<Signal>, window: Window) {
        let Some((client, pid)) = identify(conn, atoms, window) else { return };
        let unread = Unread { source: client, pid, window: window as isize };
        let demanding = window_state(conn, atoms, window)
            .is_some_and(|states| states.contains(&atoms.demands_attention));
        if demanding {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.seen.entry((client, window)) {
                entry.insert(unread);
                let _ = tx.send(Signal::Unread(unread));
            }
        } else if self.seen.remove(&(client, window)).is_some() {
            let _ = tx.send(Signal::Cleared(unread));
        }
    }

    fn handle(&mut self, conn: &RustConnection, atoms: &Atoms, tx: &Sender<Signal>, event: Event) {
        match event {
            Event::PropertyNotify(event) if event.atom == atoms.client_list => {
                self.rescan(conn, atoms, tx);
            }
            Event::PropertyNotify(event) if event.atom == atoms.wm_state => {
                self.evaluate(conn, atoms, tx, event.window);
            }
            // 窗口刚映射出来就开始盯它。有些 WM 更新 `_NET_CLIENT_LIST` 比映射晚，
            // 只靠列表会漏掉刚到的那一下，而消息恰好就在那一刻来。
            Event::MapNotify(event) => {
                self.subscribe(conn, event.window);
                self.evaluate(conn, atoms, tx, event.window);
            }
            Event::PropertyNotify(event) if event.atom == atoms.active_window => {
                let active = active_window(conn, atoms)
                    .and_then(|window| identify(conn, atoms, window).map(|(client, pid)| (window, client, pid)));
                let foreground = active.map(|(_, client, pid)| (client, pid));
                let _ = tx.send(Signal::Foreground(foreground));
            }
            Event::DestroyNotify(event) => {
                // 窗口没了，未读也就没地方点了：报一次清除，别让岛上留着死图标。
                let key = self.seen.keys().find(|(_, known)| *known == event.window).copied();
                if let Some(unread) = key.and_then(|key| self.seen.remove(&key)) {
                    let _ = tx.send(Signal::Cleared(unread));
                }
                self.forget(event.window);
            }
            _ => {}
        }
    }

    fn forget(&mut self, window: Window) {
        self.seen.retain(|(_, known), _| *known != window);
        self.subscribed.remove(&window);
    }
}

fn client_list(conn: &RustConnection, atoms: &Atoms) -> Option<Vec<Window>> {
    let reply = conn.get_property(false, atoms.root, atoms.client_list, AtomEnum::WINDOW, 0, 1024).ok()?.reply().ok()?;
    // 先收集再返回：直接写 `Some(reply.value32()?.collect())` 会让借用活到
    // 语句末尾，编译器会判定 reply 先于迭代器析构。
    let windows: Vec<Window> = reply.value32()?.collect();
    Some(windows)
}

fn active_window(conn: &RustConnection, atoms: &Atoms) -> Option<Window> {
    let reply = conn.get_property(false, atoms.root, atoms.active_window, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
    let window = reply.value32()?.next();
    window
}

fn window_state(conn: &RustConnection, atoms: &Atoms, window: Window) -> Option<Vec<Atom>> {
    let reply = conn.get_property(false, window, atoms.wm_state, AtomEnum::ATOM, 0, 64).ok()?.reply().ok()?;
    let states: Vec<Atom> = reply.value32()?.collect();
    Some(states)
}

/// 把窗口归到某个消息客户端。先看 WM_CLASS（最便宜也最稳定），再看进程的
/// `comm` / `exe` 名字与 `argv[0]`——Electron 系客户端的 WM_CLASS 偶尔是
/// 「electron」这种通用名，那时只有进程名能认出来。
fn identify(conn: &RustConnection, atoms: &Atoms, window: Window) -> Option<(Messenger, u32)> {
    let pid = conn
        .get_property(false, window, atoms.wm_pid, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()
        .and_then(|mut values| values.next())
        .unwrap_or(0);
    let mut tokens = Vec::new();
    if let Ok(cookie) = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64) {
        if let Ok(reply) = cookie.reply() {
            for part in reply.value.split(|byte| *byte == 0) {
                if let Ok(text) = std::str::from_utf8(part) {
                    tokens.push(text.to_ascii_lowercase());
                }
            }
        }
    }
    if pid != 0 {
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            tokens.push(comm.trim().to_ascii_lowercase());
        }
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            if let Some(name) = exe.file_name() {
                tokens.push(name.to_string_lossy().to_ascii_lowercase());
            }
        }
        if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            // 只取前两个参数：argv[0] 是程序名，argv[1] 常见是启动脚本路径；
            // 再往后可能是用户数据文件名，容易误判。
            for argument in raw.split(|byte| *byte == 0).take(2) {
                tokens.push(String::from_utf8_lossy(argument).to_ascii_lowercase());
            }
        }
    }
    let client = Messenger::ALL.into_iter().find(|client| {
        tokens.iter().any(|token| linux_hints(*client).iter().any(|hint| has_segment(token, hint)))
    })?;
    Some((client, pid))
}

/// 按非字母数字切段后整段比较。这一步是为了让 `com.qq.qq`、`/usr/bin/qq` 命中，
/// 而 `QQMusic`、`qqmusic` 不命中——它们切出来是 `qqmusic`，与 `qq` 不相等。
fn has_segment(token: &str, hint: &str) -> bool {
    token.split(|character: char| !character.is_ascii_alphanumeric()).any(|segment| segment == hint)
}

/// Linux 上的可执行名与 WM_CLASS 习惯。Windows 的 `process_names` 是 `Weixin.exe`
/// 这一套，后缀和命名都不一样，所以单列一张表，不复用。
fn linux_hints(client: Messenger) -> &'static [&'static str] {
    match client {
        Messenger::Wechat => &["wechat", "weixin"],
        Messenger::Qq => &["qq", "linuxqq"],
        Messenger::WeCom => &["wxwork", "wecom", "workweixin"],
        Messenger::Feishu => &["feishu", "lark"],
        Messenger::DingTalk => &["dingtalk", "dingding"],
    }
}

/// 每个客户端都要有非空的识别词，否则它在 Linux 上永远不会被认出来。
#[cfg(test)]
fn uncovered_clients() -> Vec<Messenger> {
    Messenger::ALL.into_iter().filter(|client| linux_hints(*client).is_empty()).collect()
}

/// 识别词到客户端的反查表，测试里直接核对归属。
#[cfg(test)]
fn targets() -> HashMap<&'static str, Messenger> {
    Messenger::ALL
        .into_iter()
        .flat_map(|client| linux_hints(client).iter().map(move |hint| (*hint, client)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_client_has_a_linux_identity() {
        assert!(uncovered_clients().is_empty(), "有客户端在 Linux 上不会被认出来");
        for client in Messenger::ALL {
            assert!(!linux_hints(client).is_empty(), "{} 缺识别词", client.name());
        }
    }

    #[test]
    fn window_class_tokens_map_to_the_right_client() {
        let identify = |token: &str| {
            super::targets()
                .into_iter()
                .find(|(hint, _)| has_segment(token, hint))
                .map(|(_, client)| client)
        };
        assert_eq!(identify("wechat"), Some(Messenger::Wechat));
        assert_eq!(identify("com.tencent.wechat"), Some(Messenger::Wechat));
        assert_eq!(identify("/opt/apps/com.tencent.wechat/files/wechat"), Some(Messenger::Wechat));
        assert_eq!(identify("com.qq.qq"), Some(Messenger::Qq));
        assert_eq!(identify("/usr/bin/linuxqq"), Some(Messenger::Qq));
        assert_eq!(identify("wxwork"), Some(Messenger::WeCom));
        assert_eq!(identify("com.electron.feishu"), Some(Messenger::Feishu));
        assert_eq!(identify("dingtalk"), Some(Messenger::DingTalk));
    }

    #[test]
    fn music_and_office_apps_are_not_mistaken_for_messengers() {
        // QQ 音乐、企业微信助手、飞书会议都是同一个厂商的别的产品，不能混进来。
        assert_eq!(
            super::targets().into_iter().find(|(hint, _)| has_segment("qqmusic", hint)).map(|(_, client)| client),
            None
        );
        assert_eq!(
            super::targets().into_iter().find(|(hint, _)| has_segment("/usr/bin/qqmusic", hint)).map(|(_, client)| client),
            None
        );
    }

    #[test]
    fn an_empty_window_list_keeps_the_watch_set_from_growing() {
        let mut watch = Watch::default();
        watch.subscribed.insert(7);
        watch.seen.insert((Messenger::Wechat, 7), Unread { source: Messenger::Wechat, pid: 100, window: 7 });
        // 列表里已经没有窗口 7 了，订阅要跟着收缩，但「已提醒」要保留到窗口真正销毁。
        let live: HashSet<Window> = HashSet::new();
        watch.subscribed.retain(|window| live.contains(window));
        assert!(watch.subscribed.is_empty());
        assert_eq!(watch.seen.len(), 1);
        watch.forget(7);
        assert!(watch.seen.is_empty());
    }

    #[test]
    fn viewing_a_client_only_forgets_that_account() {
        let mut runtime = Runtime { rx: None, seen: Vec::new(), cleared: Vec::new(), foreground: None, fresh_foreground: false };
        runtime.seen.push(Unread { source: Messenger::Wechat, pid: 100, window: 11 });
        runtime.seen.push(Unread { source: Messenger::Wechat, pid: 200, window: 22 });
        runtime.viewed_client(Messenger::Wechat, 100);
        assert_eq!(runtime.seen, vec![Unread { source: Messenger::Wechat, pid: 200, window: 22 }]);
    }

    #[test]
    fn foreground_is_reported_once_until_it_changes_again() {
        let mut runtime = Runtime { rx: None, seen: Vec::new(), cleared: Vec::new(), foreground: None, fresh_foreground: false };
        runtime.foreground = Some((Messenger::Wechat, 100));
        runtime.fresh_foreground = true;
        assert_eq!(runtime.foreground(&[Messenger::Wechat]), Some((Messenger::Wechat, 100)));
        assert_eq!(runtime.foreground(&[Messenger::Wechat]), None, "停在前台时不能反复清未读");
        runtime.fresh_foreground = true;
        assert_eq!(runtime.foreground(&[Messenger::Qq]), None, "不在关注列表里的前台不算数");
    }

    #[test]
    fn register_deduplicates_by_client_and_account() {
        let mut runtime = Runtime { rx: None, seen: Vec::new(), cleared: Vec::new(), foreground: None, fresh_foreground: false };
        let first = Unread { source: Messenger::Wechat, pid: 100, window: 11 };
        assert_eq!(runtime.register_taskbar(first, None), Some(first));
        assert_eq!(runtime.register_taskbar(Unread { window: 12, ..first }, None), None);
        assert_eq!(
            runtime.register_taskbar(Unread { pid: 200, window: 22, ..first }, None),
            Some(Unread { pid: 200, window: 22, ..first })
        );
    }

    /// 真机测试：自己建一个窗口扮成微信，设上「请求注意」，跑完整条识别链路
    /// （WM_CLASS → 客户端、`_NET_WM_PID` → 进程、属性 → 未读/清除）。
    /// 需要 X 会话：`cargo test --lib -- --ignored a_window_that_asks_for_attention`。
    #[test]
    #[ignore = "需要 X 会话，会真的建窗口"]
    fn a_window_that_asks_for_attention_is_reported_as_its_client() {
        use x11rb::protocol::xproto::{CreateWindowAux, PropMode, WindowClass};
        // `change_property8/32` 在 wrapper 层，不在 xproto 的 ConnectionExt 上。
        use x11rb::wrapper::ConnectionExt as _;
        let Ok((conn, screen)) = x11rb::connect(None) else { panic!("当前会话没有 X") };
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn, root).expect("EWMH 原子查不到");
        let window = conn.generate_id().expect("拿不到窗口号");
        // override_redirect 让窗口管理器完全不碰它：测试不该在桌面上多出窗口。
        let aux = CreateWindowAux::new().override_redirect(1);
        conn.create_window(x11rb::COPY_DEPTH_FROM_PARENT, window, root, -400, -400, 60, 40, 0, WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &aux)
            .expect("建窗口失败");
        let wm_class = conn.intern_atom(false, b"WM_CLASS").unwrap().reply().unwrap().atom;
        conn.change_property8(PropMode::REPLACE, window, wm_class, AtomEnum::STRING, b"wechat\0Wechat\0").unwrap();
        conn.change_property32(PropMode::REPLACE, window, atoms.wm_pid, AtomEnum::CARDINAL, &[std::process::id()]).unwrap();
        conn.change_property32(PropMode::REPLACE, window, atoms.wm_state, AtomEnum::ATOM, &[atoms.demands_attention]).unwrap();
        conn.map_window(window).unwrap();
        conn.flush().unwrap();

        let (tx, rx) = channel();
        let mut watch = Watch::default();
        watch.evaluate(&conn, &atoms, &tx, window);
        match rx.try_recv() {
            Ok(Signal::Unread(unread)) => {
                assert_eq!(unread.source, Messenger::Wechat, "WM_CLASS 没被认成微信");
                assert_eq!(unread.pid, std::process::id(), "进程号没读出来");
                assert_eq!(unread.window, window as isize);
            }
            _ => panic!("窗口带着「请求注意」却没报出未读"),
        }

        // 同一个窗口只提醒一次：客户端的这个属性会一直挂着，不能每轮都弹。
        watch.evaluate(&conn, &atoms, &tx, window);
        assert!(rx.try_recv().is_err(), "同一窗口重复提醒了");

        // 撤掉属性 = 用户看过了，要报一次清除。
        conn.change_property32(PropMode::REPLACE, window, atoms.wm_state, AtomEnum::ATOM, &[]).unwrap();
        conn.flush().unwrap();
        watch.evaluate(&conn, &atoms, &tx, window);
        assert!(matches!(rx.try_recv(), Ok(Signal::Cleared(unread)) if unread.source == Messenger::Wechat));

        conn.destroy_window(window).unwrap();
        conn.flush().unwrap();
    }
}
