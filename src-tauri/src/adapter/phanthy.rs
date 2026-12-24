//! PhanthyWork（每日 300 积分）
//!
//! ## 规则（官方页面实测）
//! 官方桌面客户端在**登录状态下打开**即自动发放 300 积分：按北京自然日、跨设备每日一次、不补发。
//! 因此没有「领取」按钮，也没有 SignDock 可以代点的接口。
//!
//! ## 为什么不做接口逆向
//! 官方明示：「请使用官方客户端发起请求。使用非官方客户端容易触发风控，导致账号被自动封禁。」
//! SignDock 到点只做一件事——**启动官方桌面端**，由它自己完成登录核验与积分发放。绝不代发请求。
//!
//! ## 启动后自动关闭（省内存）
//! 官方桌面端是 Electron 应用，核验发放后一直挂着会占几百 MB 内存。
//! SignDock 启动后等待 [`DEFAULT_AUTO_CLOSE_SEC`] 秒（可用 `SIGNDOCK_PHANTHY_CLOSE_SEC` 调整），
//! 先向本次启动产生的窗口发 `WM_CLOSE` 优雅退出，宽限期内仍有残留再 `TerminateProcess` 强退。
//! 因为客户端会被关掉，「今天是否已发放」不能只看进程存活：除了进程启动时间，
//! 还在 `%LOCALAPPDATA%\SignDock\phanthy_last_launch.txt` 记一个本地日期标记。
//!
//! ## 启动位置
//! 安装器把 `PhanthyWork.exe` 放到 `<盘符>:\Program Files\PhanthyWork\`（盘符不固定，例如本机在 D 盘），
//! 因此逐盘扫描 Program Files / Program Files (x86)，再兜底用户级安装目录。

use crate::adapter::{AdapterError, ProductAdapter, SignOutcome, SignStatus};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
use windows::Win32::Foundation::FILETIME;

/// 官方桌面端进程名。用于进程探测与启动。
pub const EXE_NAME: &str = "PhanthyWork.exe";
/// 官方网页（提示文案里带上，用户自己去对额度）。
pub const WEB_HOME: &str = "https://code.phanthy.com";
/// 每日固定发放额度（仅用于通知文案）。
pub const DAILY_POINTS: u32 = 300;
/// 启动后等待多久自动关闭桌面端（秒）。Electron 冷启动 + 登录核验 + 积分发放需要时间。
pub const DEFAULT_AUTO_CLOSE_SEC: u64 = 90;
/// 允许覆盖自动关闭等待秒数的环境变量（10..=3600）。
pub const CLOSE_DELAY_ENV: &str = "SIGNDOCK_PHANTHY_CLOSE_SEC";
/// 优雅关闭（WM_CLOSE）后的强退宽限期（秒）。
const FORCE_KILL_GRACE_SEC: u64 = 8;
/// 本地日期标记文件：客户端被自动关闭后，用它证明「今天已经发放过」。
const MARKER_FILE: &str = "phanthy_last_launch.txt";

pub struct PhanthyAdapter;

impl PhanthyAdapter {
    pub fn new() -> Self {
        PhanthyAdapter
    }
}

/// 自动关闭等待时长。环境变量非法或越界时回落到出厂值。
pub fn auto_close_delay() -> Duration {
    let secs = std::env::var(CLOSE_DELAY_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| (10..=3600).contains(&s))
        .unwrap_or(DEFAULT_AUTO_CLOSE_SEC);
    Duration::from_secs(secs)
}

#[async_trait::async_trait]
impl ProductAdapter for PhanthyAdapter {
    fn id(&self) -> String {
        "phanthy".into()
    }

    async fn query_sign_status(&self) -> Result<SignStatus, AdapterError> {
        Ok(if claimed_today()? {
            SignStatus::SignedToday
        } else {
            SignStatus::NotSigned
        })
    }

    async fn sign_in(&self) -> Result<SignOutcome, AdapterError> {
        // 今天已经打开过（进程仍在，或已发放并被自动关闭）：不重复启动。
        if claimed_today()? {
            return Ok(SignOutcome::AlreadySigned);
        }
        // 客户端在运行、但今天没重新打开过：今日发放大概率还没触发。
        // 再 launch 一次 Electron 往往只是把已有窗口拉到前台，未必重新核验 ——
        // 与其静默记成成功（实际没发），不如说清楚让用户手动重开一次。
        if is_running()? {
            return Ok(SignOutcome::NeedManual(format!(
                "PhanthyWork 仍在运行，但今天尚未重新打开（每日 300 积分在打开时发放）。\
                 请先完全退出 PhanthyWork，再重新打开一次以领取今日积分。"
            )));
        }
        let exe = find_exe()?;
        let launched_at = chrono::Utc::now().timestamp();
        launch(&exe)?;
        mark_launched_today();
        schedule_auto_close(launched_at);
        Ok(SignOutcome::Success(format!(
            "已启动 PhanthyWork 桌面端，官方客户端将自动核验并发放 {DAILY_POINTS} 积分；\
             {} 秒后自动关闭以节省内存",
            auto_close_delay().as_secs()
        )))
    }

    async fn account_label(&self) -> Result<String, AdapterError> {
        // 只读本机进程状态与本地日期标记，绝不联网。登录态由官方客户端自己维护。
        Ok(if claimed_today()? {
            if process_started_today()? {
                "桌面端已启动（今日 300 积分已发放，稍后自动关闭）".into()
            } else {
                "今日 300 积分已发放（桌面端已自动关闭以节省内存）".into()
            }
        } else {
            "桌面端未启动（今日尚未发放）".into()
        })
    }
}

/// 今日是否已发放：本地日期标记（已自动关闭的场景）或今天启动过的桌面端进程。
fn claimed_today() -> Result<bool, AdapterError> {
    Ok(marker_is_today() || process_started_today()?)
}

/// 桌面端今天（本地零点起）是否启动过。
fn process_started_today() -> Result<bool, AdapterError> {
    match process_created_at()? {
        None => Ok(false),
        Some(created_at) => Ok(created_at >= local_day_start_utc()),
    }
}

/// 桌面端当前是否有任何实例在运行。
fn is_running() -> Result<bool, AdapterError> {
    Ok(!matching_pids()?.is_empty())
}

fn marker_path() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA")
        .ok()
        .map(|p| Path::new(&p).join("SignDock").join(MARKER_FILE))
}

fn local_day_string() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn mark_launched_today() {
    let Some(p) = marker_path() else { return };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        p,
        format!("{}\n{}\n", local_day_string(), chrono::Utc::now().timestamp()),
    );
}

fn marker_is_today() -> bool {
    let Some(p) = marker_path() else { return false };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| s.lines().next().map(|d| d.trim() == local_day_string()))
        .unwrap_or(false)
}

/// 枚举当前所有 `PhanthyWork.exe` 的 PID。
#[cfg(windows)]
fn matching_pids() -> Result<Vec<u32>, AdapterError> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: 快照句柄用后必关（见函数末尾）；枚举期间句柄保持有效。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|e| AdapterError::Http(format!("无法枚举进程：{e}")))?;

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut pids = Vec::new();

    // SAFETY: 快照有效、entry 大小正确；每个调用都检查返回码。
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case(EXE_NAME) {
                pids.push(entry.th32ProcessID);
            }
            match unsafe { Process32NextW(snapshot, &mut entry) } {
                Ok(()) => continue,
                Err(_) => break,
            }
        }
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    Ok(pids)
}

/// 单个进程的创建时间（Unix 秒）。进程已退出或无权限时返回 None。
#[cfg(windows)]
fn created_at_of(pid: u32) -> Option<i64> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: OpenProcess 失败就跳过该实例，不影响结论；句柄随即关闭。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: 四个 FILETIME 指针均指向有效栈上对象。
    let got = if unsafe {
        GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
    }
    .is_ok()
    {
        filetime_to_unix_s(&creation)
    } else {
        None
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    got
}

/// 桌面端各实例中「最早创建」的那个的时间戳（Unix 秒）。None = 没有在运行。
#[cfg(windows)]
fn process_created_at() -> Result<Option<i64>, AdapterError> {
    Ok(matching_pids()?
        .into_iter()
        .filter_map(created_at_of)
        .min())
}

/// 非 Windows（仅保证能编译；产品本身只支持 Windows）。
#[cfg(not(windows))]
fn matching_pids() -> Result<Vec<u32>, AdapterError> {
    Err(AdapterError::Business("PhanthyWork 仅支持 Windows".into()))
}

#[cfg(not(windows))]
fn process_created_at() -> Result<Option<i64>, AdapterError> {
    Err(AdapterError::Business("PhanthyWork 仅支持 Windows".into()))
}

/// FILETIME（100ns 间隔，1601-01-01 起）→ Unix 秒。
#[cfg(windows)]
fn filetime_to_unix_s(ft: &FILETIME) -> Option<i64> {
    let v = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    if v == 0 {
        return None;
    }
    // FILETIME 与 Unix 纪元相差 11644473600 秒
    let secs = (v / 10_000_000) as i128 - 11_644_473_600i128;
    Some(secs as i64)
}

/// 本地今日零点的时间戳（Unix 秒）。与 scheduler::day_start 同源（北京时区机器即北京零点）。
fn local_day_start_utc() -> i64 {
    use chrono::{Local, TimeZone};
    let now = Local::now();
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .map(|d| d.timestamp())
        .unwrap_or_else(|| now.timestamp())
}

/// 定位 PhanthyWork.exe。找不到时给出可读提示（安装器可能选别的盘符）。
fn find_exe() -> Result<PathBuf, AdapterError> {
    for p in candidate_paths() {
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(AdapterError::Business(format!(
        "未找到 {EXE_NAME}。请先安装 PhanthyWork 桌面端（{WEB_HOME}）"
    )))
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    // 逐盘扫描「Program Files」风格目录：安装器允许自选盘符（本机就在 D 盘）
    for root in drive_roots() {
        for sub in ["Program Files", "Program Files (x86)"] {
            v.push(root.join(sub).join("PhanthyWork").join(EXE_NAME));
        }
    }
    // 用户级安装（不经安装器，纯 zip 解压）
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        v.push(
            Path::new(&local)
                .join("Programs")
                .join("PhanthyWork")
                .join(EXE_NAME),
        );
    }
    v
}

fn drive_roots() -> Vec<PathBuf> {
    (b'A'..=b'Z')
        .map(|c| PathBuf::from(format!("{}:\\", c as char)))
        .filter(|p| p.is_dir())
        .collect()
}

/// 启动官方桌面端。GUI 子系统不会弹控制台；子进程句柄丢弃即脱离。
fn launch(exe: &Path) -> Result<(), AdapterError> {
    std::process::Command::new(exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| AdapterError::Http(format!("启动 PhanthyWork 失败：{e}")))
}

/// 后台延时关闭：独立 OS 线程，不依赖 Tokio/SignDock 的运行时，也不阻塞签到流程。
#[cfg(windows)]
fn schedule_auto_close(launched_at: i64) {
    let delay = auto_close_delay();
    std::thread::Builder::new()
        .name("phanthy-auto-close".into())
        .spawn(move || {
            std::thread::sleep(delay);
            close_processes_started_after(launched_at - 2);
        })
        .ok();
}

#[cfg(not(windows))]
fn schedule_auto_close(_launched_at: i64) {}

/// 只关闭本次启动产生的 PhanthyWork 实例（启动时刻之后创建的进程），
/// 避免误伤用户此前自己打开的实例。先发 WM_CLOSE 优雅退出，宽限期后仍有残留再强退。
#[cfg(windows)]
fn close_processes_started_after(min_created_at: i64) {
    let targets_now = || {
        matching_pids()
            .unwrap_or_default()
            .into_iter()
            .filter(|pid| {
                created_at_of(*pid)
                    .map(|t| t >= min_created_at)
                    .unwrap_or(false)
            })
            .collect::<Vec<u32>>()
    };

    let targets = targets_now();
    if targets.is_empty() {
        return;
    }
    post_wm_close(&targets);

    for _ in 0..(FORCE_KILL_GRACE_SEC * 2) {
        if targets_now().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    for pid in targets_now() {
        force_kill(pid);
    }
}

/// 向属于目标 PID 的可见顶层窗口投递 WM_CLOSE（Electron 正常退出路径，保住登录态）。
#[cfg(windows)]
fn post_wm_close(pids: &Vec<u32>) {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    // SAFETY: lparam 指向本函数栈上的 pids，EnumWindows 同步回调期间一直有效。
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let pids = &*(lparam.0 as *const Vec<u32>);
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != 0 && pids.contains(&pid) && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            // SAFETY: hwnd 来自 EnumWindows；PostMessageW 失败也无妨（后面有强退兜底）。
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(pids as *const Vec<u32> as isize));
    }
}

/// 优雅关闭无效时的兜底：强退残留进程，确保内存真正释放。
#[cfg(windows)]
fn force_kill(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    // SAFETY: OpenProcess 失败就跳过；句柄随即关闭。
    if let Ok(h) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
        unsafe {
            let _ = TerminateProcess(h, 0);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    use windows::Win32::Foundation::FILETIME;

    #[cfg(windows)]
    fn ft(low: u32, high: u32) -> FILETIME {
        FILETIME {
            dwLowDateTime: low,
            dwHighDateTime: high,
        }
    }

    #[cfg(windows)]
    #[test]
    fn zero_filetime_is_none() {
        assert_eq!(filetime_to_unix_s(&ft(0, 0)), None);
    }

    /// Unix 纪元 1970-01-01T00:00:00Z 对应的 FILETIME 是 116444736000000000（100ns 计数）。
    #[cfg(windows)]
    #[test]
    fn unix_epoch_maps_to_zero() {
        let v = 116_444_736_000_000_000u64;
        let f = ft((v & 0xFFFF_FFFF) as u32, (v >> 32) as u32);
        assert_eq!(filetime_to_unix_s(&f), Some(0));
    }

    /// FILETIME 起点（1601-01-01，值为 1 个 100ns 单位）落在 Unix 纪元之前。
    #[cfg(windows)]
    #[test]
    fn filetime_one_tick_is_pre_epoch() {
        // 1 个 100ns 单位 → 0 秒差 → Unix 秒 = -11644473600（1601 年）
        assert_eq!(filetime_to_unix_s(&ft(1, 0)).unwrap(), -11_644_473_600);
    }

    #[test]
    fn candidate_paths_include_program_files_per_drive() {
        // 至少包含一个「Program Files\PhanthyWork\PhanthyWork.exe」候选
        let any = candidate_paths()
            .iter()
            .any(|p| p.to_string_lossy().contains("PhanthyWork"));
        assert!(any, "候选路径里必须能定位 PhanthyWork 目录");
    }

    /// 真实调用 ToolHelp + GetProcessTimes 这条链路（不 panic、时间戳合理）。
    /// 结果本身不固定：没装/没运行 PhanthyWork 的机器返回 None 也是对的，
    /// 这里只保证枚举链路走得通、返回的时间戳晚于 1970。
    #[test]
    fn live_process_probe_returns_a_sane_timestamp() {
        let got = process_created_at().expect("枚举进程不应报错");
        if let Some(t) = got {
            assert!(t > 0, "进程创建时间应晚于 1970：{t}");
        }
    }

    /// 今日零点的边界：必须落在「0–24 小时前」，落在今天之外说明日界算错了。
    #[test]
    fn local_day_start_is_within_today() {
        let start = local_day_start_utc();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let age = now - start;
        assert!(
            age >= 0 && age <= 86_400,
            "今日零点应落在 0–24 小时前，实际 {age} 秒"
        );
    }

    #[test]
    fn auto_close_delay_is_within_sane_bounds() {
        let secs = auto_close_delay().as_secs();
        assert!(
            (10..=3600).contains(&secs),
            "自动关闭等待时间应在 10..=3600 秒内，实际 {secs}"
        );
        assert_eq!(DEFAULT_AUTO_CLOSE_SEC, 90);
    }

    #[test]
    fn local_day_string_matches_today() {
        assert_eq!(
            local_day_string(),
            chrono::Local::now().format("%Y-%m-%d").to_string()
        );
    }
}
