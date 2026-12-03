//! 毛玻璃皮肤的背景亮度采样。
//!
//! 在岛体四周（窗口区域之外）取少量屏幕像素，估计岛背后的明暗，让着色深浅刚好
//! 保证白字可读。读屏比读自己的缓冲区慢（Windows 是 `GetPixel`，X11 是一次
//! `GetImage` 往返），所以放在后台线程里每 1.5 秒采一次，渲染线程只读结果；
//! 切回经典皮肤时线程随 `Sampler` 一起退出。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};

#[derive(Default)]
struct Shared {
    points: Vec<(i32, i32)>,
    color: Option<[f32; 3]>,
}

pub struct Sampler {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

impl Sampler {
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (state, flag) = (shared.clone(), stop.clone());
        let _ = std::thread::Builder::new().name("daozai-backdrop".into()).spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                let points = state.lock().map(|s| s.points.clone()).unwrap_or_default();
                if !points.is_empty() {
                    let color = crate::glass::backdrop_estimate(&sample(&points));
                    if let (Some(color), Ok(mut s)) = (color, state.lock()) {
                        s.color = Some(color);
                    }
                }
                for _ in 0..15 {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        Self { shared, stop }
    }

    /// 采样点（屏幕物理坐标）。
    pub fn set_points(&self, points: Vec<(i32, i32)>) {
        if let Ok(mut s) = self.shared.lock() {
            if s.points != points {
                s.points = points;
            }
        }
    }

    pub fn color(&self) -> Option<[f32; 3]> {
        self.shared.lock().ok().and_then(|s| s.color)
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn sample(points: &[(i32, i32)]) -> Vec<[f32; 3]> {
    unsafe {
        let dc = GetDC(None);
        if dc.0.is_null() {
            return Vec::new();
        }
        let out = points
            .iter()
            .filter_map(|&(x, y)| {
                let c = GetPixel(dc, x, y).0;
                // CLR_INVALID：点在屏幕外或被裁掉。
                (c != 0xFFFF_FFFF).then(|| [(c & 0xFF) as f32 / 255.0, ((c >> 8) & 0xFF) as f32 / 255.0, ((c >> 16) & 0xFF) as f32 / 255.0])
            })
            .collect();
        let _ = ReleaseDC(None, dc);
        out
    }
}

/// X11 上没有 `GetPixel`，用根的 `GetImage` 逐点取。每个点一次往返，15 个点
/// 在 1.5 秒一次的前提下开销可以忽略；Wayland 会话下根窗口拿不到别的窗口内容，
/// 读回来是黑的，界面上就退化成默认深浅（不会崩，也不会乱跳）。
#[cfg(not(windows))]
fn sample(points: &[(i32, i32)]) -> Vec<[f32; 3]> {
    let Some(x11) = crate::x11_surface::X11::connect() else { return Vec::new() };
    points.iter().filter_map(|&(x, y)| x11.pixel(x, y)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 采样线程的节拍是 1.5 秒，等两拍才有第一次结果。
    #[test]
    #[ignore = "需要 X 服务器，单独运行看真实取色"]
    fn samples_the_live_desktop() {
        let sampler = Sampler::start();
        // 岛体下方的三个点，换成本机任意屏内位置都可以。
        sampler.set_points(vec![(200, 600), (960, 900), (1000, 1100)]);
        std::thread::sleep(Duration::from_millis(1800));
        let color = sampler.color().expect("应该有采样结果");
        println!("backdrop={color:?} 8bit={:?}", color.map(|c| (c * 255.0).round() as u8));
        assert!(color.iter().all(|c| (0.0..=1.0).contains(c)), "通道值要归一化");
        // 采样结果直接喂给玻璃着色：能把白字的对比度抬到可读；没有采样时退回默认深浅。
        let estimate = crate::glass::backdrop_estimate(&[color]).expect("至少要有一个样本");
        println!("glass_tint(sample)={:.3} glass_tint(None)={:.3}", crate::glass::glass_tint(Some(estimate), false), crate::glass::glass_tint(None, false));
        assert!(estimate.iter().all(|c| (0.0..=1.0).contains(c)));
    }

    #[test]
    fn out_of_screen_points_are_skipped_not_faked() {
        // 负面坐标和超远点由 X 服务器拒绝，采样结果里不能凭空多出黑色。
        #[cfg(not(windows))]
        {
            let got = sample(&[(-100_000, -100_000), (60_000, 60_000)]);
            assert!(got.is_empty(), "屏幕外的点不该给出颜色：{got:?}");
        }
    }
}
