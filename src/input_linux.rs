//! 输入法状态（fcitx5）。
//!
//! Windows 能问前台窗口要 HKL 与 IME 模式；X11 上没有窗口级的「当前输入法」，
//! 中文用户跑的是 fcitx5，就向它的 D-Bus 控制器要。接口名是
//! `org.fcitx.Fcitx.Controller1`（不是 `Fcitx5.Controller1`），路径 `/controller`。
//!
//! 没有 fcitx5 时返回 None、界面不提示：XKB 的 group 切换是键盘布局，和中文输入法
//! 的「中/英」不是一回事，混在一起报会误伤只用布局切换的人。

use std::sync::Mutex;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};

const DEST: &str = "org.fcitx.Fcitx5";
const PATH: &str = "/controller";
const IFACE: &str = "org.fcitx.Fcitx.Controller1";

/// Windows 的 `HKL & 0x3FF` 里这几个数字对应语言，`input::State::label` 就是按它们
/// 出文案的。Linux 侧沿用这套编码，两个平台共用同一段提示代码。
pub(crate) const ZH: usize = 4;
pub(crate) const EN: usize = 9;
const JA: usize = 17;
const KO: usize = 18;

struct Probe {
    conn: Connection,
}

impl Probe {
    fn connect() -> Option<Self> {
        Some(Self { conn: Connection::session().ok()? })
    }

    /// 当前输入法标识与是否处于激活状态。
    ///
    /// `State` 的取值在 deepin 25 + fcitx5 上实测为：**1 = 输入法开着，2 = 关掉了**
    /// （`fcitx5-remote` 也报同样的数）。0 只在没有输入上下文时出现，按「开着」处理，
    /// 免得切窗口时误报一次「英语」。
    fn read(&self) -> Option<(usize, bool)> {
        let proxy = Proxy::new(&self.conn, DEST, PATH, IFACE).ok()?;
        let method = proxy.call::<_, _, String>("CurrentInputMethod", &()).ok()?;
        let state = proxy.call::<_, _, i32>("State", &()).ok().unwrap_or(1);
        let active = state != 2;
        // 关掉输入法时 fcitx5 会把当前输入法切成 `keyboard-cn` 这类键盘布局，
        // 名字本身已经说明是英文，不必再看状态。
        Some((layout_of(&method), active))
    }
}

struct Cached {
    probe: Option<Probe>,
    /// 连接失败后暂时不再重试的时刻，免得 fcitx5 没装时每半秒建一次总线连接。
    retry_at: Option<Instant>,
}

static CACHE: Mutex<Cached> = Mutex::new(Cached { probe: None, retry_at: None });

/// 当前输入法：`(语言编码, 是否激活)`。
pub fn read() -> Option<(usize, bool)> {
    let mut cache = CACHE.lock().ok()?;
    if cache.probe.is_none() {
        if cache.retry_at.is_some_and(|at| at > Instant::now()) {
            return None;
        }
        cache.probe = Probe::connect();
        if cache.probe.is_none() {
            cache.retry_at = Some(Instant::now() + Duration::from_secs(30));
            return None;
        }
    }
    let value = cache.probe.as_ref()?.read();
    if value.is_none() {
        // fcitx5 被重启或总线抖动：丢掉连接，过几秒再试。
        cache.probe = None;
        cache.retry_at = Some(Instant::now() + Duration::from_secs(5));
    }
    value
}

/// 输入法标识 → 语言编码。
///
/// fcitx5 的标识形如 `com.sogou.ime.ng.fcitx5.deepin`、`pinyin`、`mozc`、
/// `keyboard-us`；键盘布局类一律当英语。
fn layout_of(method: &str) -> usize {
    let name = method.to_ascii_lowercase();
    const CHINESE: [&str; 12] = [
        "pinyin", "sogou", "wubi", "cangjie", "zhuyin", "chewing", "bopomofo", "rime", "hallelujah", "shuangpin", "ziranma", "chinese",
    ];
    const JAPANESE: [&str; 4] = ["mozc", "anthy", "kkc", "japanese"];
    const KOREAN: [&str; 3] = ["hangul", "korean", "naby"];
    // 关掉输入法时 fcitx5 切到的是键盘布局（`keyboard-cn` / `keyboard-us`），
    // 名字里带国别但语义是英文，必须排在最前面判掉。
    if name.starts_with("keyboard") || name.starts_with("xkb") {
        return EN;
    }
    if name.is_empty() {
        return EN;
    }
    if CHINESE.iter().any(|key| name.contains(key)) {
        return ZH;
    }
    if JAPANESE.iter().any(|key| name.contains(key)) {
        return JA;
    }
    if KOREAN.iter().any(|key| name.contains(key)) {
        return KO;
    }
    EN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_codes_match_the_windows_hkl_table() {
        // 本机实测的搜狗输入法标识。
        assert_eq!(layout_of("com.sogou.ime.ng.fcitx5.deepin"), ZH);
        assert_eq!(layout_of("pinyin"), ZH);
        assert_eq!(layout_of("rime"), ZH);
        assert_eq!(layout_of("mozc"), JA);
        assert_eq!(layout_of("hangul"), KO);
        assert_eq!(layout_of("keyboard-us"), EN);
        assert_eq!(layout_of("keyboard-de"), EN);
        // 关掉输入法后 fcitx5 切到的就是这个，名字带 cn 但语义是英文。
        assert_eq!(layout_of("keyboard-cn"), EN);
        assert_eq!(layout_of("xkb-us"), EN);
        // 空的或没见过的标识按英语处理，至少不会报成中文。
        assert_eq!(layout_of(""), EN);
        assert_eq!(layout_of("something-new"), EN);
    }

    #[test]
    #[ignore = "需要正在运行的 fcitx5，单独运行看当前输入法"]
    fn prints_the_live_input_method() {
        let value = read();
        println!("fcitx5 current = {value:?}");
        // 没装 fcitx5 时这里是 None，不算失败。
    }
}
