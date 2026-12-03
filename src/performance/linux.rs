//! Linux 采样：/proc 与 sysfs 就够了，不需要常驻的驱动进程。
//!
//! 口径尽量对齐 Windows 版（`performance/windows.rs`），界面只写一份：
//! - 处理器占用按「时间占比」算，与 Windows 的按时间口径一致（不是按频率折算）；
//! - 网络速率是各网卡收发的字节/秒之和，跳过回环与容器虚拟网卡；
//! - 磁盘速率是整盘（不是分区）的读写字节/秒，活动时间是 io_ticks 占比；
//! - 程序排行按同名进程合并，处理器占用是全机占比，读写含文件与管道。
use super::{Metric, Process, Reading, Volume, LIST_LEN};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// `/proc/stat` 里的一行处理器时间：总时间、空闲时间（含 iowait）、内核态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ticks {
    total: u64,
    idle: u64,
    kernel: u64,
}

/// 整盘的一次读数：读/写扇区（扇区固定 512 字节）与累计 I/O 时间（毫秒）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiskRow {
    read: u64,
    write: u64,
    ticks: u64,
}

#[derive(Default)]
pub(super) struct Sampler {
    cpu: Option<Ticks>,
    cores: Option<Vec<Ticks>>,
    net: Option<(Instant, HashMap<String, [u64; 2]>)>,
    disk: Option<(Instant, HashMap<String, DiskRow>)>,
    /// 上一次的程序占用：进程号 → (处理器时间片, 读写字节)。
    processes: Option<(Instant, HashMap<i32, (u64, u64)>)>,
    /// 上一次的整机功耗读数（RAPL 能量计数，微焦）。
    energy: Option<(Instant, u64)>,
    /// 显卡探测结果。`gpu_ready` 为 true 时 `gpu` 才是最终结论（可能为空）。
    gpu: Option<Gpu>,
    gpu_ready: bool,
    /// 上一次的 RC6 驻留时间（毫秒）与时刻。
    rc6: Option<(Instant, u64)>,
    volumes: Option<(Instant, Vec<Volume>)>,
    page_size: Option<u64>,
}

impl Sampler {
    #[cfg(test)]
    pub fn read(&mut self, now: Instant, detail: bool, temperature: bool) -> Reading {
        self.read_requested(now, detail, temperature, 0)
    }

    pub fn read_requested(&mut self, now: Instant, detail: bool, temperature: bool, power: u16) -> Reading {
        let mut r = Reading::default();
        let text = read("/proc/stat").unwrap_or_default();
        let (total, cores) = cpu_ticks(&text);
        if let Some((prev, cur)) = self.cpu.zip(total) {
            r.cpu = load(prev, cur);
        }
        self.cpu = total;
        // 逐核读数很便宜，常驻的「核心点阵」也要用，所以一直采。
        if let (Some(prev), Some(cur)) = (&self.cores, &cores) {
            if prev.len() == cur.len() {
                (r.cores, r.cpu_kernel) = core_loads(prev, cur);
            }
        }
        self.cores = cores;
        if let Some(text) = read("/proc/meminfo") {
            memory(&meminfo(&text), &mut r);
        }
        self.net_reading(now, &mut r);
        self.disk_reading(now, &mut r);
        // 三联环与常驻指标都要看显卡，所以一直采。
        r.gpu = self.gpu_busy(now);
        if temperature {
            r.cpu_temp = cpu_temperature();
        }
        if let Some(mhz) = read("/proc/cpuinfo").as_deref().and_then(cpuinfo_mhz) {
            r.cpu_mhz = Some(mhz);
        }
        if detail || power & Metric::CpuPower.bit() != 0 {
            r.cpu_watts = self.cpu_watts(now);
        }
        if detail {
            self.read_detail(now, &mut r);
        } else {
            self.processes = None;
        }
        r
    }

    fn net_reading(&mut self, now: Instant, r: &mut Reading) {
        let Some(next) = read("/proc/net/dev").map(|t| net_bytes(&t)) else { return };
        if let Some((at, prev)) = &self.net {
            let secs = now.duration_since(*at).as_secs_f64();
            if secs > 0. && secs <= 5. {
                r.network = std::array::from_fn(|i| {
                    let mut changes = next.iter().filter_map(|(name, bytes)| bytes[i].checked_sub(prev.get(name)?[i])).peekable();
                    changes.peek()?;
                    Some((changes.map(|n| n as f64).sum::<f64>() / secs) as f32)
                });
            }
        }
        r.net_total = Some(next.values().fold([0, 0], |t, v| [t[0] + v[0], t[1] + v[1]]));
        r.link_speed = default_interface().and_then(|name| link_speed(&name));
        self.net = Some((now, next));
    }

    fn disk_reading(&mut self, now: Instant, r: &mut Reading) {
        let Some(text) = read("/proc/diskstats") else { return };
        let whole = whole_disks();
        let next = diskstats(&text, &whole);
        if let Some((at, prev)) = &self.disk {
            let secs = now.duration_since(*at).as_secs_f64();
            if secs > 0. && secs <= 5. {
                let delta = |pick: fn(&DiskRow) -> u64| -> Option<f32> {
                    let mut changes = next.iter().filter_map(|(name, row)| pick(row).checked_sub(pick(prev.get(name)?))).peekable();
                    changes.peek()?;
                    Some((changes.map(|n| n as f64 * 512.).sum::<f64>() / secs) as f32)
                };
                r.disk = [delta(|row| row.read), delta(|row| row.write)];
                // io_ticks 是磁盘真正忙着的时间；多块盘并行时会超过实际时长，截到 100%。
                let busy = next.iter().filter_map(|(name, row)| row.ticks.checked_sub(prev.get(name)?.ticks)).max();
                r.disk_active = busy.map(|ms| ((ms as f64 / (secs * 1000.)) * 100.).clamp(0., 100.) as f32);
            }
        }
        self.disk = Some((now, next));
    }

    /// 整机功耗：RAPL 的能量计数差分。读不到（多数发行版只允许 root）就换 hwmon 的直接读数。
    fn cpu_watts(&mut self, now: Instant) -> Option<f32> {
        let Some(joules) = rapl_microjoules() else { return hwmon_power_watts() };
        let previous = self.energy.replace((now, joules));
        let (at, before) = previous?;
        let secs = now.duration_since(at).as_secs_f64();
        if !(0.2..=10.).contains(&secs) {
            return None;
        }
        let delta = joules.checked_sub(before)?;
        // 计数器回绕时直接放弃这一次，避免报一个荒唐的数。
        (delta < 1_000_000_000_000).then(|| (delta as f64 / 1e6 / secs) as f32).filter(|watts| *watts > 0.)
    }

    /// 显卡占用率。
    ///
    /// 没有跨驱动统一的接口：amdgpu 直接给 `gpu_busy_percent`；i915 / xe 只暴露
    /// 省电状态（RC6）的驻留毫秒数，用「不在 RC6 里的时间占比」反推。两者都用
    /// 「引擎忙的时间占比」这一口径，和 Windows 的 GPU 占用率含义接近，数值不会
    /// 完全逐点相同（轻载时 i915 可能仍处在 RC6，读数偏低）。
    fn gpu_busy(&mut self, now: Instant) -> Option<f32> {
        if !self.gpu_ready {
            self.gpu_ready = true;
            self.gpu = probe_gpu();
        }
        let gpu = self.gpu.as_ref()?;
        let milliseconds = match &gpu.usage {
            GpuUsage::Percent(path) => {
                return read(path)?.trim().parse::<f32>().ok().map(|busy| busy.clamp(0., 100.));
            }
            GpuUsage::Rc6(path) => read(path)?.trim().parse::<u64>().ok()?,
        };
        let previous = self.rc6.replace((now, milliseconds));
        let (at, before) = previous?;
        let elapsed = now.duration_since(at).as_millis() as f64;
        let idle = milliseconds.checked_sub(before)? as f64;
        // 刚接上采样、计数器回绕、或换算出的比例明显不合理时就跳过这一轮。
        if !(200.0..=10_000.).contains(&elapsed) || idle > elapsed * 1.5 {
            return None;
        }
        Some(((1.0 - idle / elapsed) * 100.).clamp(0., 100.) as f32)
    }

    /// 显卡探测结果。第一次要扫 sysfs、可能还要调一次 lspci，所以缓存下来。
    fn gpu(&mut self) -> Option<&Gpu> {
        if !self.gpu_ready {
            self.gpu_ready = true;
            self.gpu = probe_gpu();
        }
        self.gpu.as_ref()
    }

    /// 展开页才需要的统计：程序排行、内存构成、分区容量。
    fn read_detail(&mut self, now: Instant, r: &mut Reading) {
        let page = *self.page_size.get_or_insert_with(page_size);
        let threads = self.cores.as_ref().map_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()), Vec::len).max(1) as f64;
        let elapsed = self.processes.as_ref().map(|(at, _)| now.duration_since(*at).as_secs_f64());
        let mut programs: HashMap<String, Process> = HashMap::new();
        let mut biggest: HashMap<String, u64> = HashMap::new();
        let mut times = HashMap::new();
        for entry in processes(page) {
            let (cpu, io) = match (&self.processes, elapsed) {
                (Some((_, prev)), Some(secs)) if secs > 0. && secs <= 5. => match prev.get(&entry.pid) {
                    // 时间片固定 100 Hz（内核对 /proc 一律按 USER_HZ 报）。
                    Some((ticks, bytes)) => (
                        entry.ticks.checked_sub(*ticks).map_or(0., |delta| (delta as f64 / (secs * 100. * threads) * 100.).min(100.) as f32),
                        entry.io.checked_sub(*bytes).map_or(0., |delta| (delta as f64 / secs) as f32),
                    ),
                    None => (0., 0.),
                },
                _ => (0., 0.),
            };
            times.insert(entry.pid, (entry.ticks, entry.io));
            let program = programs.entry(entry.name.to_lowercase()).or_insert_with(|| Process { name: entry.name.clone(), ..Default::default() });
            program.cpu += cpu;
            program.io += io;
            if program.pid == 0 || entry.memory > top_memory(&biggest, &entry.name) {
                program.pid = entry.pid as usize;
                biggest.insert(entry.name.to_lowercase(), entry.memory);
            }
            program.memory += entry.memory;
        }
        let warm = elapsed.is_some();
        self.processes = Some((now, times));
        let mut programs: Vec<_> = programs.into_values().filter(|p| !p.name.is_empty()).collect();
        programs.sort_by(|a, b| b.memory.cmp(&a.memory));
        r.by_memory = programs.iter().take(LIST_LEN).cloned().collect();
        if warm {
            programs.sort_by(|a, b| b.io.total_cmp(&a.io));
            r.by_io = programs.iter().take(5).filter(|p| p.io > 0.).cloned().collect();
            programs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
            r.by_cpu = programs.into_iter().take(LIST_LEN).filter(|p| p.cpu > 0.).collect();
        }
        if self.volumes.as_ref().is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_secs(15)) {
            self.volumes = Some((now, volumes()));
        }
        r.volumes = self.volumes.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        // 显卡型号与显存只有展开页才看，探测结果会缓存，不会反复调 lspci。
        if let Some(gpu) = self.gpu() {
            r.gpu_name = gpu.name.clone();
            r.video_memory = gpu.video_memory();
        }
    }
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// 显卡的一项探测结果：名字、占用率的读法、显存计数器的路径。
struct Gpu {
    name: String,
    usage: GpuUsage,
    /// 专用显存（`已用`、`总量`）的 sysfs 路径；核显没有这两个文件。
    vram: Option<(String, String)>,
}

enum GpuUsage {
    /// amdgpu：直接给出占用率百分比。
    Percent(String),
    /// i915 / xe：RC6 省电状态的驻留毫秒数，靠差分反推占用率。
    Rc6(String),
}

impl Gpu {
    fn video_memory(&self) -> Option<(u64, u64)> {
        let (used, total) = self.vram.as_ref()?;
        let used = read(used)?.trim().parse::<u64>().ok()?;
        let total = read(total)?.trim().parse::<u64>().ok()?;
        (total > 0).then_some((used, total))
    }
}

/// 找一张真正能报数的显卡。虚拟输出（`vkms`、`simpledrm`）和既没有占用率、
/// 也没有 RC6 计数的驱动直接跳过；一块都找不到就返回 None，界面上显示「—」。
fn probe_gpu() -> Option<Gpu> {
    let mut cards: Vec<std::path::PathBuf> = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
            name.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        })
        .collect();
    cards.sort();
    for card in cards {
        let base = card.display().to_string();
        let Some(uevent) = read(&format!("{base}/device/uevent")) else { continue };
        let driver = field(&uevent, "DRIVER").unwrap_or_default();
        let usage = if let Some(path) = existing(&format!("{base}/device/gpu_busy_percent")) {
            GpuUsage::Percent(path)
        } else if let Some(path) = existing(&format!("{base}/power/rc6_residency_ms"))
            .or_else(|| existing(&format!("{base}/gt/gt0/rc6_residency_ms")))
        {
            GpuUsage::Rc6(path)
        } else {
            continue;
        };
        let vram = Some((format!("{base}/device/mem_info_vram_used"), format!("{base}/device/mem_info_vram_total")))
            .filter(|(used, total)| std::path::Path::new(used).exists() && std::path::Path::new(total).exists());
        // PCI_ID 是 `厂商:设备` 的十六进制；lspci 不可用时靠它查 pci.ids。
        let pci = field(&uevent, "PCI_ID").and_then(|id| {
            let (vendor, device) = id.split_once(':')?;
            Some((u16::from_str_radix(vendor, 16).ok()?, u16::from_str_radix(device, 16).ok()?))
        });
        let slot = field(&uevent, "PCI_SLOT_NAME");
        let name = slot
            .as_deref()
            .and_then(lspci_name)
            .or_else(|| pci.and_then(|(vendor, device)| pci_ids_name(vendor, device)))
            .unwrap_or_else(|| driver_name(&driver).to_string());
        return Some(Gpu { name: tidy_gpu_name(&name), usage, vram });
    }
    None
}

fn field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix('=').map(|value| value.trim().to_string()))
}

fn existing(path: &str) -> Option<String> {
    std::path::Path::new(path).exists().then(|| path.to_string())
}

/// 驱动自报的名字，作为型号查不到时的兜底。
fn driver_name(driver: &str) -> &'static str {
    match driver {
        "i915" | "xe" => "Intel Graphics",
        "amdgpu" | "radeon" => "AMD Radeon",
        "nouveau" => "NVIDIA GPU",
        "virtio_gpu" => "Virtio GPU",
        "vmwgfx" => "VMware SVGA",
        _ => "Graphics",
    }
}

/// `lspci -mm -s <槽位>` 的厂商与型号：输出里型号被引号括着，第 3、5 段就是。
fn lspci_name(slot: &str) -> Option<String> {
    let output = std::process::Command::new("lspci").args(["-mm", "-s", slot]).output().ok()?;
    output.status.success().then_some(())?;
    parse_lspci(&String::from_utf8_lossy(&output.stdout))
}

fn parse_lspci(text: &str) -> Option<String> {
    let fields: Vec<&str> = text.split('"').collect();
    let (vendor, device) = (fields.get(3)?.trim(), fields.get(5)?.trim());
    (!vendor.is_empty() && !device.is_empty()).then(|| format!("{vendor} {device}"))
}

/// 直接查 `/usr/share/misc/pci.ids`：lspci 没装时的退路。文件 1.5 MB 左右，
/// 只在展开页第一次采样时扫一遍。
fn pci_ids_name(vendor: u16, device: u16) -> Option<String> {
    let text = ["/usr/share/misc/pci.ids", "/usr/share/hwdata/pci.ids"].into_iter().find_map(read)?;
    ids_lookup(&text, vendor, device)
}

fn ids_lookup(text: &str, vendor: u16, device: u16) -> Option<String> {
    let want_vendor = format!("{vendor:04x}");
    let want_device = format!("{device:04x}");
    let mut in_vendor = false;
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        if !line.starts_with('\t') {
            // 厂商行：`8086  Intel Corporation`
            in_vendor = line.split_once(' ').is_some_and(|(id, _)| id == want_vendor);
            continue;
        }
        if !in_vendor {
            continue;
        }
        // 设备行是单个制表符缩进；子系统行有两个，`split_once` 后 id 为空，不会误匹配。
        if let Some((id, name)) = line.trim_start_matches('\t').split_once(char::is_whitespace) {
            if id == want_device {
                return Some(name.trim().to_string());
            }
        }
    }
    None
}

/// 把 PCI 的全称收成界面上好看的样子：
/// 「Intel Corporation Raptor Lake-P [Iris Xe Graphics]」→「Intel Iris Xe Graphics」。
fn tidy_gpu_name(name: &str) -> String {
    let plain = name.replace(" Corporation", "").replace("(R)", "").replace("(TM)", "").replace(", Inc.", "");
    // 取最后一个方括号：AMD 的记录先写厂商别名 `[AMD/ATI]`，真正的型号在后面。
    let core = match plain.rsplit_once('[') {
        Some((_, inner)) => inner.split(']').next().unwrap_or(inner),
        None => plain.as_str(),
    };
    // 一条 PCI 记录常把几个同芯片的型号写在一起：「Radeon RX 6600/6600 XT」。
    let core = core.split('/').next().unwrap_or(core).trim();
    let vendor = if plain.contains("Intel") {
        Some("Intel")
    } else if plain.contains("NVIDIA") {
        Some("NVIDIA")
    } else if plain.contains("AMD") || plain.contains("ATI") || plain.contains("Advanced Micro") {
        Some("AMD")
    } else {
        None
    };
    match vendor {
        // 型号里已经带了厂商名就不要重复。
        Some(vendor) if core.to_ascii_lowercase().contains(vendor.to_ascii_lowercase().as_str()) => core.to_string(),
        Some(vendor) => format!("{vendor} {core}"),
        None => core.to_string(),
    }
}

fn top_memory(biggest: &HashMap<String, u64>, name: &str) -> u64 {
    biggest.get(&name.to_lowercase()).copied().unwrap_or(0)
}

/// `/proc/stat` 的首行是全部处理器，`cpu0…` 是逐个逻辑处理器。
fn cpu_ticks(text: &str) -> (Option<Ticks>, Option<Vec<Ticks>>) {
    let mut total = None;
    let mut cores = Vec::new();
    for line in text.lines() {
        let Some((label, rest)) = line.split_once(char::is_whitespace) else { continue };
        if !label.starts_with("cpu") {
            continue;
        }
        match &label[3..] {
            "" => total = ticks(rest),
            n if n.parse::<u32>().is_ok() => match ticks(rest) {
                Some(t) => cores.push(t),
                None => return (total, None),
            },
            _ => {}
        }
    }
    (total, (!cores.is_empty()).then_some(cores))
}

/// user nice system idle iowait irq softirq steal。guest 已计入 user，不重复加。
fn ticks(rest: &str) -> Option<Ticks> {
    let values: Vec<u64> = rest.split_whitespace().take(8).filter_map(|v| v.parse().ok()).collect();
    if values.len() < 4 {
        return None;
    }
    let at = |i: usize| values.get(i).copied().unwrap_or(0);
    Some(Ticks {
        total: values.iter().take(8).sum(),
        idle: at(3) + at(4),
        kernel: at(2) + at(5) + at(6),
    })
}

fn load(prev: Ticks, cur: Ticks) -> Option<f32> {
    let total = cur.total.checked_sub(prev.total)?;
    (total > 0).then(|| (100. * total.saturating_sub(cur.idle.saturating_sub(prev.idle)) as f64 / total as f64) as f32)
}

/// 逐核占用率，以及内核态（内核时间减去空闲）占全部处理器时间的比例。
fn core_loads(prev: &[Ticks], cur: &[Ticks]) -> (Vec<f32>, Option<f32>) {
    let (mut kernel_busy, mut all) = (0u64, 0u64);
    let loads = prev
        .iter()
        .zip(cur)
        .map(|(a, b)| {
            let (total, idle, kernel) = (b.total.saturating_sub(a.total), b.idle.saturating_sub(a.idle), b.kernel.saturating_sub(a.kernel));
            kernel_busy += kernel.saturating_sub(idle);
            all += total;
            if total > 0 { (100. * total.saturating_sub(idle) as f64 / total as f64) as f32 } else { 0. }
        })
        .collect();
    (loads, (all > 0).then(|| (100. * kernel_busy as f64 / all as f64) as f32))
}

/// `/proc/meminfo` 的数值都是 kB。-1 表示这一项不存在。
fn meminfo(text: &str) -> HashMap<&str, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let value = rest.split_whitespace().next()?.parse().ok()?;
            Some((key, value))
        })
        .collect()
}

fn memory(info: &HashMap<&str, u64>, r: &mut Reading) {
    let get = |key: &str| info.get(key).copied().unwrap_or(0);
    let (total, free) = (get("MemTotal"), get("MemFree"));
    if total == 0 {
        return;
    }
    // 内核 3.14 之前没有 MemAvailable：退回「空闲 + 缓存 + 缓冲」。
    let available = match get("MemAvailable") {
        0 => free + get("Buffers") + get("Cached") + get("SReclaimable"),
        value => value,
    };
    r.memory = Some((total.saturating_sub(available) * 1024, total * 1024));
    r.memory_free = Some(free * 1024);
    r.memory_cache = Some((get("Cached") + get("SReclaimable") + get("Buffers")) * 1024);
    // 与 Windows 的「非分页池」对应：Slab 里回收不掉的那部分。
    r.memory_kernel = Some(get("SUnreclaim") * 1024);
}

/// `/proc/net/dev` 的两列计数器：收、发字节。
fn net_bytes(text: &str) -> HashMap<String, [u64; 2]> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim();
        if virtual_interface(name) {
            continue;
        }
        let values: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        // 收：第 1 列字节；发：第 9 列字节。
        if let (Some(rx), Some(tx)) = (values.first(), values.get(8)) {
            out.insert(name.to_string(), [*rx, *tx]);
        }
    }
    out
}

/// 回环与容器/网桥虚拟网卡会把同一份流量重复算一遍，Windows 侧也不统计它们。
fn virtual_interface(name: &str) -> bool {
    const VIRTUAL: [&str; 8] = ["docker", "veth", "br-", "virbr", "lxc", "podman", "cni", "flannel"];
    name == "lo" || VIRTUAL.iter().any(|prefix| name.starts_with(prefix))
}

/// `/proc/route` 的默认路由决定「当前上网用的那张网卡」，链路速率取它的。
fn default_interface() -> Option<String> {
    let text = read("/proc/net/route")?;
    text.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let name = fields.next()?;
        // 目的地址为 0 的是默认路由。
        (fields.next()? == "00000000" && fields.next()? != "00000000").then(|| name.to_string())
    })
}

/// 链路速率（比特每秒）。
///
/// 有线的 `/sys/class/net/<if>/speed` 直接给出协商速率，无线网卡读它会返回
/// EINVAL（802.11 的速率随时在变，不归 sysfs 管），所以要向 `iw` 要当前连接速率。
fn link_speed(name: &str) -> Option<u64> {
    let wired = read(&format!("/sys/class/net/{name}/speed"))
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|mbps| *mbps > 0);
    wired.map(|mbps| mbps * 1_000_000).or_else(|| {
        let output = tool("iw", &["dev", name, "link"])?;
        output.status.success().then_some(())?;
        parse_iw_bitrate(&String::from_utf8_lossy(&output.stdout))
    })
}

/// 跑一个只在 sbin 里的系统工具。
///
/// 从桌面会话启动时 PATH 未必带 `/usr/sbin`（systemd 的用户服务尤其如此），
/// 而 `iw`、`wpctl` 这类工具恰恰只装在那儿，所以按 PATH 找不到就试几个固定位置。
fn tool(name: &str, args: &[&str]) -> Option<std::process::Output> {
    let mut candidates = vec![name.to_string()];
    candidates.extend(["/usr/sbin", "/sbin", "/usr/local/sbin"].map(|dir| format!("{dir}/{name}")));
    candidates.into_iter().find_map(|program| std::process::Command::new(program).args(args).output().ok())
}

/// `iw dev wlan0 link` 里的一行：`        tx bitrate: 288.2 MBit/s`。
/// 老驱动不带方向前缀，写成 `bitrate: 54.0 MBit/s`，两种都认，优先发送方向。
fn parse_iw_bitrate(text: &str) -> Option<u64> {
    let mut fallback = None;
    for line in text.lines() {
        let Some((prefix, rest)) = line.trim().split_once("bitrate:") else { continue };
        let Some(number) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.) else {
            continue;
        };
        // 单位是 Mbit/s；老驱动写的是 "54.0 MBit/s"，统一按兆比特处理。
        let mbps = (number * 1_000_000.) as u64;
        if prefix.trim() == "tx" {
            return Some(mbps);
        }
        fallback = fallback.or(Some(mbps));
    }
    fallback
}

/// `/sys/block` 里列出的都是整盘，分区不在其中。
fn whole_disks() -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir("/sys/block") else { return HashSet::new() };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| !name.starts_with("loop") && !name.starts_with("ram") && !name.starts_with("zram"))
        .collect()
}

/// `/proc/diskstats`：域 3 是读扇区、7 是写扇区、13 是 I/O 时间（毫秒）。
fn diskstats(text: &str, whole: &HashSet<String>) -> HashMap<String, DiskRow> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 13 {
            continue;
        }
        let name = fields[2];
        if !whole.is_empty() && !whole.contains(name) {
            continue;
        }
        let value = |i: usize| fields.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        out.insert(name.to_string(), DiskRow { read: value(5), write: value(9), ticks: value(12) });
    }
    out
}

/// `/proc/cpuinfo` 的「cpu MHz」逐核报告，取平均作为当前频率。
fn cpuinfo_mhz(text: &str) -> Option<f32> {
    let values: Vec<f64> = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "cpu MHz").then(|| value.trim().parse::<f64>().ok())?
        })
        .collect();
    (!values.is_empty()).then(|| (values.iter().sum::<f64>() / values.len() as f64) as f32)
}

/// CPU 温度：优先 coretemp/k10temp 这类处理器自己的传感器，其次是内核的封装温度。
/// acpitz 只是机箱环境温度，最后才用。
fn cpu_temperature() -> Option<f32> {
    for preferred in [&["coretemp", "k10temp", "zenpower", "cpu_thermal", "soc_thermal"][..], &["acpitz"][..]] {
        let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") else { break };
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(name) = std::fs::read_to_string(dir.join("name")) else { continue };
            if !preferred.contains(&name.trim()) {
                continue;
            }
            if let Some(celsius) = std::fs::read_to_string(dir.join("temp1_input")).ok().and_then(|v| v.trim().parse::<f64>().ok()) {
                // hwmon 用毫摄氏度。
                if (1_000. ..=150_000.).contains(&celsius) {
                    return Some((celsius / 1000.) as f32);
                }
            }
        }
    }
    let entries = std::fs::read_dir("/sys/class/thermal").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(kind) = std::fs::read_to_string(dir.join("type")) else { continue };
        if !matches!(kind.trim(), "x86_pkg_temp" | "cpu-thermal" | "cpu_thermal" | "soc_thermal") {
            continue;
        }
        if let Some(celsius) = std::fs::read_to_string(dir.join("temp")).ok().and_then(|v| v.trim().parse::<f64>().ok()) {
            if (1_000. ..=150_000.).contains(&celsius) {
                return Some((celsius / 1000.) as f32);
            }
        }
    }
    None
}

/// RAPL 的能量计数（微焦），同一台机器上只有一个 package 计数器时最有意义。
fn rapl_microjoules() -> Option<u64> {
    for path in ["/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0/energy_uj"] {
        if let Some(value) = read(path).and_then(|v| v.trim().parse::<u64>().ok()) {
            return Some(value);
        }
    }
    None
}

/// 处理器的 hwmon 功耗（微瓦），有就直接用，不用差分。
fn hwmon_power_watts() -> Option<f32> {
    let entries = std::fs::read_dir("/sys/class/hwmon").ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(name) = std::fs::read_to_string(dir.join("name")) else { continue };
        if !matches!(name.trim(), "coretemp" | "k10temp" | "zenpower" | "rapl") {
            continue;
        }
        for file in ["power1_average", "power1_input"] {
            if let Some(microwatts) = std::fs::read_to_string(dir.join(file)).ok().and_then(|v| v.trim().parse::<f64>().ok()) {
                if (1_000_000. ..=200_000_000.).contains(&microwatts) {
                    return Some((microwatts / 1e6) as f32);
                }
            }
        }
    }
    None
}

/// 页大小：用自身两个口径交叉算出来，省掉一次 libc 依赖。
fn page_size() -> u64 {
    let pages = read("/proc/self/statm").and_then(|t| t.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()));
    let rss = read("/proc/self/status").and_then(|t| {
        t.lines().find_map(|line| line.strip_prefix("VmRSS:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
    });
    match (pages, rss) {
        (Some(pages), Some(kb)) if pages > 0 && kb > 0 => (kb * 1024 / pages).max(1024),
        _ => 4096,
    }
}

struct Entry {
    pid: i32,
    name: String,
    ticks: u64,
    memory: u64,
    io: u64,
}

fn processes(page: u64) -> Vec<Entry> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) else { continue };
        let dir = entry.path();
        let Some((name, ticks)) = read(&dir.join("stat").to_string_lossy()).as_deref().and_then(proc_stat) else { continue };
        let memory = read(&dir.join("statm").to_string_lossy()).as_deref().and_then(statm_rss).map_or(0, |pages| pages * page);
        let io = read(&dir.join("io").to_string_lossy()).as_deref().map_or(0, proc_io);
        out.push(Entry { pid, name, ticks, memory, io });
    }
    out
}

/// `pid (comm) state …`：comm 里可能有空格和括号，所以从最后一个 `)` 往后切。
fn proc_stat(text: &str) -> Option<(String, u64)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text[open + 1..close].to_string();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // 去掉 state 之后，utime 是第 12 个、stime 是第 13 个（整行第 14、15 个）。
    let value = |i: usize| rest.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Some((name, value(11) + value(12)))
}

/// `/proc/<pid>/statm` 的第 2 列是常驻页数。
fn statm_rss(text: &str) -> Option<u64> {
    text.split_whitespace().nth(1)?.parse().ok()
}

/// `rchar` + `wchar`：文件、管道、套接字全部读写，不只是磁盘。
fn proc_io(text: &str) -> u64 {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            matches!(key, "rchar" | "wchar").then(|| value.trim().parse::<u64>().ok())?
        })
        .sum()
}

/// 本地分区：`df` 已经处理了 btrfs 子卷、绑定挂载这些麻烦事，只保留真实块设备。
fn volumes() -> Vec<Volume> {
    let Ok(output) = std::process::Command::new("df").arg("-kP").output() else { return Vec::new() };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, Volume)> = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // Filesystem 1024-blocks Used Available Capacity Mounted-on
        if fields.len() < 6 || !fields[0].starts_with("/dev/") {
            continue;
        }
        let mount = fields[5..].join(" ");
        if !seen.insert(mount.clone()) {
            continue;
        }
        let (Ok(total), Ok(used)) = (fields[1].parse::<u64>(), fields[2].parse::<u64>()) else { continue };
        out.push((mount.clone(), Volume { letter: volume_letter(&mount), used: used * 1024, total: total * 1024 }));
    }
    // 根分区排第一，其余按容量从大到小，和 Windows 的盘符顺序一致地稳定。
    out.sort_by(|a, b| (a.0 != "/", std::cmp::Reverse(a.1.total)).cmp(&(b.0 != "/", std::cmp::Reverse(b.1.total))));
    out.into_iter().map(|(_, volume)| volume).collect()
}

/// `Volume` 只有一个字符的位置：根分区给 `/`，其余取挂载点首字母（`/home` → `H`）。
fn volume_letter(mount: &str) -> char {
    if mount == "/" {
        return '/';
    }
    mount
        .trim_start_matches('/')
        .chars()
        .find(|ch| ch.is_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase())
        .unwrap_or('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 典型的两核 `/proc/stat`（USER_HZ=100）。
    const STAT: &str = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 50 0 25 400 25 0 0 0 0 0\ncpu1 50 0 25 400 25 0 0 0 0 0\nintr 1\nctxt 2\n";

    #[test]
    fn processor_time_splits_aggregate_and_cores() {
        let (total, cores) = cpu_ticks(STAT);
        let total = total.expect("整体行");
        assert_eq!((total.total, total.idle, total.kernel), (1000, 850, 50));
        let cores = cores.expect("逐核行");
        assert_eq!(cores.len(), 2);
        assert_eq!((cores[0].total, cores[0].idle, cores[0].kernel), (500, 425, 25));
    }

    #[test]
    fn usage_is_the_share_of_time_that_was_not_idle() {
        let prev = ticks("100 0 50 800 50 0 0 0 0 0").unwrap();
        // 再过一个周期：忙 100、闲 100。
        let cur = ticks("200 0 50 900 50 0 0 0 0 0").unwrap();
        assert_eq!(load(prev, cur), Some(50.));
        assert_eq!(load(prev, prev), None, "没有时间流过时不能报占用率");
        assert_eq!(load(cur, prev), None, "计数器回退时不能报负数");
    }

    #[test]
    fn core_loads_report_kernel_share_and_survive_a_hot_plugged_core() {
        let prev: Vec<_> = (0..2).map(|_| ticks("100 0 50 800 50 0 0 0 0 0").unwrap()).collect();
        let mut cur: Vec<_> = (0..2).map(|_| ticks("200 0 100 800 50 0 0 0 0 0").unwrap()).collect();
        let (loads, kernel) = core_loads(&prev, &cur);
        assert_eq!(loads, [100., 100.]);
        // 内核时间 50、全忙，占全部时间的 1/3。
        assert_eq!(kernel, Some(100. * 50. / 150.));
        cur.push(ticks("0 0 0 0 0 0 0 0 0 0").unwrap());
        // 核数不一致时上层会直接跳过，这里只保证不越界。
        assert_eq!(core_loads(&prev, &cur).0.len(), 2);
    }

    #[test]
    fn memory_uses_available_not_free_so_cache_stays_in_the_bar() {
        let info = meminfo("MemTotal:       16000000 kB\nMemFree:         2000000 kB\nMemAvailable:    9000000 kB\nBuffers:          200000 kB\nCached:          5000000 kB\nSReclaimable:     500000 kB\nSUnreclaim:       300000 kB\n");
        let mut r = Reading::default();
        memory(&info, &mut r);
        let (used, total) = r.memory.unwrap();
        assert_eq!(total, 16_000_000 * 1024);
        assert_eq!(used, (16_000_000 - 9_000_000) * 1024);
        assert_eq!(r.memory_free, Some(2_000_000 * 1024));
        assert_eq!(r.memory_cache, Some((5_000_000 + 500_000 + 200_000) * 1024));
        assert_eq!(r.memory_kernel, Some(300_000 * 1024));
    }

    #[test]
    fn memory_without_memavailable_falls_back_to_cache_plus_free() {
        let info = meminfo("MemTotal: 1000 kB\nMemFree: 200 kB\nBuffers: 100 kB\nCached: 300 kB\nSReclaimable: 0 kB\n");
        let mut r = Reading::default();
        memory(&info, &mut r);
        assert_eq!(r.memory, Some((400 * 1024, 1000 * 1024)));
    }

    #[test]
    fn network_skips_loopback_and_container_interfaces() {
        let text = "Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 5000 50 0 0 0 0 0 0 5000 50 0 0 0 0 0 0\n  wlan0: 1000 10 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n docker0: 9000 90 0 0 0 0 0 0 9000 90 0 0 0 0 0 0\n veth1a2b: 7 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0\n";
        let map = net_bytes(text);
        assert_eq!(map.len(), 1);
        assert_eq!(map["wlan0"], [1000, 200]);
    }

    #[test]
    fn diskstats_only_counts_whole_disks() {
        let whole: HashSet<String> = ["nvme0n1", "sda"].into_iter().map(str::to_owned).collect();
        let text = "\
 259 0 nvme0n1 100 0 2000 30 200 0 4000 40 0 70 70 0 0 0 0
 259 1 nvme0n1p1 90 0 1800 25 200 0 4000 40 0 65 65 0 0 0 0
   7 0 loop0 1 0 8 0 0 0 0 0 0 0 0 0 0 0
   8 0 sda 10 0 16 1 20 0 32 2 0 3 3 0 0 0 0";
        let rows = diskstats(text, &whole);
        assert_eq!(rows.len(), 2, "分区与 loop 不能重复计入");
        assert_eq!(rows["nvme0n1"], DiskRow { read: 2000, write: 4000, ticks: 70 });
        assert_eq!(rows["sda"].read, 16);
    }

    #[test]
    fn process_stat_survives_names_with_spaces_and_brackets() {
        // comm 里带空格与括号：只能从最后一个 `)` 之后解析数值。
        let text = "1234 (Web Content (x86)) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 3 0 999 1000000 500 18446744073709551615";
        let (name, ticks) = proc_stat(text).unwrap();
        assert_eq!(name, "Web Content (x86)");
        assert_eq!(ticks, 300, "utime 250 + stime 50");
        assert_eq!(statm_rss("1000 250 40 20 0 30 0"), Some(250));
        assert_eq!(proc_io("rchar: 100\nwchar: 23\nsyscr: 2\nsyscw: 1\nread_bytes: 7\nwrite_bytes: 9\n"), 123);
    }

    #[test]
    fn clock_reports_the_average_of_per_core_values() {
        assert_eq!(cpuinfo_mhz("processor\t: 0\ncpu MHz\t\t: 1000.000\nprocessor\t: 1\ncpu MHz\t\t: 3000.000\n"), Some(2000.));
        assert_eq!(cpuinfo_mhz("processor\t: 0\n"), None);
    }

    #[test]
    fn volume_letters_fit_the_single_character_slot() {
        assert_eq!(volume_letter("/"), '/');
        assert_eq!(volume_letter("/home"), 'H');
        assert_eq!(volume_letter("/run/media/ouyu/backup"), 'R');
        assert_eq!(volume_letter("//"), '/');
    }

    #[test]
    fn default_route_ignores_host_routes_and_the_other_gateway_field() {
        // 接口 目的地址 网关 标志 …
        let router = |first: &str, dest: &str, gateway: &str| format!("Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n{first} {dest} {gateway} 0003 0 0 600 00000000 0 0 0\n");
        assert!(default_interface_matches(&router("wlan0", "00000000", "0102A8C0"), Some("wlan0")));
        assert!(default_interface_matches(&router("eth0", "0000A8C0", "00000000"), None));
    }

    /// `default_interface` 直接读 /proc，测试里换成同一段解析逻辑。
    fn default_interface_matches(text: &str, expected: Option<&str>) -> bool {
        let found = text.lines().skip(1).find_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            (fields.next()? == "00000000" && fields.next()? != "00000000").then(|| name.to_string())
        });
        found.as_deref() == expected
    }

    #[test]
    fn reads_the_current_wireless_bitrate() {
        // 真实 `iw dev wlan0 link` 的输出片段：速率前面可能还有 RX/TX 计数行。
        let link = "Connected to 11:22:33:44:55:66 (on wlan0)\n\tSSID: Home\n\tfreq: 5180.0\n\tsignal: -47 dBm\n\tRX: 123456 bytes\n\tTX: 234567 bytes\n\tbitrate: 433.3 MBit/s\n";
        assert_eq!(parse_iw_bitrate(link), Some(433_300_000));
        // 主流版本带方向前缀，取发送方向的速率。
        let current = "Connected to 74:ad:cb:a4:9e:00 (on wlp0s20f3)\n\tSSID: Home\n\tsignal: -70 dBm\n\trx bitrate: 288.2 MBit/s 80MHz HE-MCS 3\n\ttx bitrate: 144.1 MBit/s 80MHz HE-MCS 1\n";
        assert_eq!(parse_iw_bitrate(current), Some(144_100_000));
        // 只有接收方向时退而取它，不能当成没有速率。
        let rx_only = "\trx bitrate: 288.2 MBit/s 80MHz\n";
        assert_eq!(parse_iw_bitrate(rx_only), Some(288_200_000));
        assert_eq!(parse_iw_bitrate("\ttx bitrate: 0.0 MBit/s\n"), None, "零速率按没连上处理");
    }

    #[test]
    fn wireless_that_is_not_connected_reports_nothing() {
        assert_eq!(parse_iw_bitrate("Not connected.\n"), None);
        assert_eq!(parse_iw_bitrate(""), None, "空输出不能当成 0 速率");
    }

    #[test]
    #[ignore = "读本机 /proc 与 sysfs，单独运行看真实读数"]
    fn prints_the_live_reading() {
        let mut sampler = Sampler::default();
        // 程序排行要两次采样才出得来，所以真等一秒。
        sampler.read(Instant::now(), false, true);
        std::thread::sleep(Duration::from_secs(1));
        sampler.read(Instant::now(), true, true);
        std::thread::sleep(Duration::from_secs(1));
        let reading = sampler.read(Instant::now(), true, true);
        println!(
            "cpu={:?} kernel={:?} cores={} mhz={:?} temp={:?} watts={:?}\ngpu={:?} name={:?} vram={:?}\nmemory={:?} free={:?} cache={:?} kernel_mem={:?}\nnet={:?} total={:?} link={:?} disk={:?} active={:?}\nvolumes={:?}\nby_cpu={:?}",
            reading.cpu,
            reading.cpu_kernel,
            reading.cores.len(),
            reading.cpu_mhz,
            reading.cpu_temp,
            reading.cpu_watts,
            reading.gpu,
            reading.gpu_name,
            reading.video_memory,
            reading.memory,
            reading.memory_free,
            reading.memory_cache,
            reading.memory_kernel,
            reading.network,
            reading.net_total,
            reading.link_speed,
            reading.disk,
            reading.disk_active,
            reading.volumes.iter().map(|v| (v.letter, v.used / 1024 / 1024, v.total / 1024 / 1024)).collect::<Vec<_>>(),
            reading.by_cpu.iter().map(|p| (p.name.as_str(), p.cpu, p.memory / 1024 / 1024)).collect::<Vec<_>>(),
        );
        assert!(reading.cpu.is_some() && reading.memory.is_some(), "至少要能读到处理器与内存");
        assert!(!reading.by_cpu.is_empty() && !reading.by_memory.is_empty(), "程序排行要能出来");
        assert!(reading.cores.len() > 1, "逐核占用率要能出来");
        assert!(!reading.gpu_name.is_empty(), "显卡型号要能认出来");
    }

    #[test]
    fn lspci_reports_vendor_and_model() {
        let line = "00:02.0 \"VGA compatible controller\" \"Intel Corporation\" \"Raptor Lake-P [Iris Xe Graphics]\" -r04 -p00 \"Huawei Technologies Co., Ltd.\" \"Device 3e6a\"";
        assert_eq!(parse_lspci(line).as_deref(), Some("Intel Corporation Raptor Lake-P [Iris Xe Graphics]"));
        assert_eq!(parse_lspci(""), None);
        // 只有槽位、没有型号（某些虚拟显卡）不能拼出半个名字。
        assert_eq!(parse_lspci("00:02.0"), None);
    }

    #[test]
    fn gpu_names_are_shortened_for_the_ring_label() {
        assert_eq!(tidy_gpu_name("Intel Corporation Raptor Lake-P [Iris Xe Graphics]"), "Intel Iris Xe Graphics");
        assert_eq!(tidy_gpu_name("Advanced Micro Devices, Inc. [AMD/ATI] Navi 23 [Radeon RX 6600/6600 XT]"), "AMD Radeon RX 6600");
        assert_eq!(tidy_gpu_name("NVIDIA Corporation GA104 [GeForce RTX 3070]"), "NVIDIA GeForce RTX 3070");
        // 没有方括号时原样保留；厂商名已经写在型号里就不重复加。
        assert_eq!(tidy_gpu_name("Intel Graphics"), "Intel Graphics");
        assert_eq!(tidy_gpu_name("AMD Radeon Graphics"), "AMD Radeon Graphics");
    }

    #[test]
    fn pci_ids_lookup_walks_vendor_then_device() {
        // 真实 pci.ids 的缩进：厂商顶格、设备一个制表符、子系统两个。
        let text = "# comment\n8086  Intel Corporation\n\ta7a0  Raptor Lake-P [Iris Xe Graphics]\n\t\t1e50  Some board\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t73ff  Navi 23\n";
        assert_eq!(ids_lookup(text, 0x8086, 0xa7a0).as_deref(), Some("Raptor Lake-P [Iris Xe Graphics]"));
        assert_eq!(ids_lookup(text, 0x1002, 0x73ff).as_deref(), Some("Navi 23"));
        // 设备号属于别的厂商时不能串到上一个厂商名下。
        assert_eq!(ids_lookup(text, 0x1002, 0xa7a0), None);
        assert_eq!(ids_lookup(text, 0x1234, 0x5678), None);
    }

    #[test]
    fn uevent_fields_are_read_by_exact_key() {
        let text = "DRIVER=i915\nPCI_CLASS=30000\nPCI_ID=8086:A7A0\nPCI_SLOT_NAME=0000:00:02.0\n";
        assert_eq!(field(text, "DRIVER").as_deref(), Some("i915"));
        assert_eq!(field(text, "PCI_ID").as_deref(), Some("8086:A7A0"));
        assert_eq!(field(text, "PCI_SLOT_NAME").as_deref(), Some("0000:00:02.0"));
        assert_eq!(field(text, "PCI"), None, "不能把 PCI_ID 当成 PCI");
        assert_eq!(field(text, "MODALIAS"), None);
    }

    #[test]
    fn driver_fallback_names_cover_the_common_stacks() {
        assert_eq!(driver_name("i915"), "Intel Graphics");
        assert_eq!(driver_name("amdgpu"), "AMD Radeon");
        assert_eq!(driver_name("nouveau"), "NVIDIA GPU");
        assert_eq!(driver_name("something-new"), "Graphics");
    }
}
