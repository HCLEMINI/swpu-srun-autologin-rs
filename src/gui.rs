//! windui 0.40.0 界面 + 系统托盘 + 后台监控线程
//!
//! 功能与旧 Win32 原生 GUI 完全一致：状态显示 / 连接 / 断开 / 立即检测 /
//! 账号与线路 / 间隔·自启·守护·DNS修复·WiFi / 运行日志 / 最小化到任务栏 / 关闭隐藏到托盘 / 关机注销。
//!
//! 性能取舍（面向 <10MB 私有内存）：
//! - 使用 vendored windui 的「单缓冲软件光栅」补丁（省掉一份整窗后备缓冲）
//! - 默认 150% 界面缩放（100%–175% 热切换，显式 override 绕过默认 125% 封顶）
//! - 固定窗口尺寸（不提供最大化），帧缓冲大小恒定
//! - 不主动聚焦任何输入框（避免启动即加载中文输入法 TSF，约省 6MB）
//! - 自绘日志视图按行裁剪绘制，只复制最近 6 万字日志
//! - 内存读数 1 秒采样一次，读数字面变化才触发重绘

use std::cell::{Cell, RefCell};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use windui::core::{EventCtx, Widget};
use windui::event::{Event, Key, MouseButton, PointerKind};
use windui::geometry::{Color, Insets, Rect, Size};
use windui::prelude::*;
use windui::render::{Canvas, Paint};
use windui::style::Style;
use windui::text::{TextEngine, TextStyle};

use crate::config;
use crate::config::Config;
use crate::srun::{self, SrunClient};
use crate::wifi;

// ------------------------------------------------------------------ //
//  调色板（Cobalt & Porcelain）
// ------------------------------------------------------------------ //
const C_BG: u32 = 0xE9F0F9;
const C_WHITE: u32 = 0xFFFFFF;
const C_TEXT: u32 = 0x0F172A;
const C_SUBTEXT: u32 = 0x5B6B82;
const C_MUTED: u32 = 0x8496AE;
const C_ACCENT: u32 = 0x2563EB;
const C_ACCENT_SOFT: u32 = 0xDBEAFE;
const C_TAB_BG: u32 = 0xEDF4FC;
const C_CARD_BORDER: u32 = 0xD3DFEF;
const C_LINE: u32 = 0xE3ECF8;
const C_LOG_BG: u32 = 0xF6F9FD;
const C_ONLINE: u32 = 0x2E8B57;
const C_OFFLINE: u32 = 0xC0392B;
const C_BUSY: u32 = 0xE08A00;
const C_OTHER: u32 = 0x2F6FDE;
const C_GRAY: u32 = 0x8899AA;

fn color(hex: u32) -> Color {
    Color::hex(hex)
}

fn paint(hex: u32) -> Paint {
    Paint::fill(Color::hex(hex))
}

// ------------------------------------------------------------------ //
//  共享状态 / 命令通道（后台线程与 UI 线程之间）
// ------------------------------------------------------------------ //
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Online,
    Offline,
    Busy,
    /// 其他网络在线(热点/家宽, 非校园网) —— 跳过登录
    OtherNet,
}

pub enum Cmd {
    Check,
    Login,
    Logout,
    #[allow(dead_code)]
    Reload,
}

pub struct Shared {
    /// 完整日志文本(内存维护, 自绘日志视图按行读取)
    pub log_text: String,
    /// 日志版本号: 每次 push_log 自增, UI 定时轮询据此判断是否需要重绘
    pub log_rev: u64,
    pub status: Status,
    pub cfg: Config,
    /// 用户手动[断开]后暂停自动重连 —— 直到点[连接]/保存设置/检测到已在线才恢复。
    /// 否则注销后 ~20s 又被自动登录回来, 违背用户意愿
    pub manual_offline: bool,
    /// 当前校园网会话介质(在线时由探测更新, 供状态行显示 有线/无线)
    pub medium: crate::netinfo::Medium,
}

static SHARED: OnceLock<Arc<Mutex<Shared>>> = OnceLock::new();
static CMD_TX: OnceLock<mpsc::Sender<Cmd>> = OnceLock::new();
/// 物理网络切换串行锁(连点下拉框时按顺序执行, 避免并发提权打架)
static MEDIA_SWITCH_LOCK: Mutex<()> = Mutex::new(());

const DOMAINS: [&str; 5] = ["@yd", "@ydyx", "@dxwx", "@stu", "@tch"];
const DOMAIN_NAMES: [&str; 5] = ["移动无线 · @yd", "移动有线 · @ydyx", "电信 · @dxwx", "学生 · @stu", "教师 · @tch"];
const DOMAIN_SHORT: [&str; 5] = ["移动无线", "移动有线", "电信", "学生", "教师"];

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn client_from_cfg(cfg: &Config) -> SrunClient {
    SrunClient {
        server: cfg.server.clone(),
        ac_id: cfg.ac_id.clone(),
        username: cfg.username.clone(),
        password: cfg.password.clone(),
        domain: cfg.domain.clone(),
    }
}

/// 本地时间(年-月-日 时:分:秒)
fn local_time() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
}

pub(crate) fn push_log(msg: &str) {
    let line = format!("{}  {}", local_time(), msg);
    if let Some(s) = SHARED.get() {
        if let Ok(mut g) = s.lock() {
            g.log_text.push('\n');
            g.log_text.push_str(&line);
            // 截断: 只保留最近约 6 万字符(约 800 行)
            if g.log_text.len() > 60_000 {
                let mut cut = g.log_text.len() - 60_000;
                // 截断点必须落在字符边界上, 否则切在 emoji 多字节中间会 panic
                while cut > 0 && !g.log_text.is_char_boundary(cut) {
                    cut -= 1;
                }
                g.log_text = g.log_text[cut..].to_string();
            }
            g.log_rev = g.log_rev.wrapping_add(1);
        }
    }
    // 同步落盘: 关机注销等事件进程随关机消亡, 只有文件日志事后可查
    crate::logger::append_line(&line);
}

// ------------------------------------------------------------------ //
//  界面缩放（默认 150%，运行时可调 100%–175%）
// ------------------------------------------------------------------ //
fn apply_zoom(ui: &Ui, target: f32) -> f32 {
    let target = config::clamp_ui_scale(target);
    // 运行时缩放：windui 在事件分发返回后投递消息调整窗口尺寸与重绘
    let actual = windui::platform::win32::set_active_ui_scale(Some(target)).unwrap_or(target);
    ui.scale.set(actual);
    ui.zoom_text.set(format!("{:.0}%", actual * 100.0));
    // 立即持久化，下次启动保持所选比例（只写 shared 里的完整配置，不读未保存输入框）
    let snapshot = SHARED.get().and_then(|s| {
        s.lock().ok().map(|mut g| {
            g.cfg.ui_scale = actual;
            g.cfg.clone()
        })
    });
    if let Some(cfg) = snapshot {
        let _ = config::save(&cfg);
    }
    push_log(&format!("界面缩放: {:.0}%", actual * 100.0));
    actual
}

/// 按档位缩放：dir > 0 放大，dir < 0 缩小；返回 (生效比例, 是否发生变化)
fn step_zoom(ui: &Ui, dir: i32) -> (f32, bool) {
    let cur = ui.scale.get();
    let target = if dir > 0 {
        ZOOM_LEVELS.iter().copied().find(|&s| s > cur + 0.005)
    } else {
        ZOOM_LEVELS.iter().copied().rev().find(|&s| s < cur - 0.005)
    };
    match target {
        Some(t) => (apply_zoom(ui, t), true),
        None => (cur, false),
    }
}

fn on_zoom_step(ui: &Ui, dir: i32, ctx: &mut EventCtx) {
    let (actual, changed) = step_zoom(ui, dir);
    if changed {
        ctx.toast_ok(&format!("界面缩放 {:.0}%", actual * 100.0));
    } else if dir > 0 {
        ctx.toast(&format!("已是最大缩放 {:.0}%", actual * 100.0));
    } else {
        ctx.toast(&format!("已是最小缩放 {:.0}%", actual * 100.0));
    }
    ctx.mark_layout_dirty();
    ctx.mark_dirty_all();
}

fn set_status(s: Status) {
    if let Some(shared) = SHARED.get() {
        if let Ok(mut g) = shared.lock() {
            g.status = s;
        }
    }
}

// ------------------------------------------------------------------ //
//  后台监控线程（与旧版逻辑一致）
// ------------------------------------------------------------------ //
/// NetState → 界面状态
fn status_of(st: srun::NetState) -> Status {
    match st {
        srun::NetState::Authenticated => Status::Online,
        srun::NetState::OtherNet => Status::OtherNet,
        srun::NetState::NeedLogin | srun::NetState::NoNet => Status::Offline,
    }
}

/// 探测(包一层 srun::probe): 在线时同步判定会话介质
fn probe(server: &str) -> srun::NetState {
    let (st, ip) = srun::probe(server);
    if st == srun::NetState::Authenticated {
        let m = crate::netinfo::medium_of_ip(ip.as_deref().unwrap_or(""));
        if let Some(s) = SHARED.get() {
            if let Ok(mut g) = s.lock() {
                g.medium = m;
            }
        }
    }
    st
}

fn worker_loop(shared: Arc<Mutex<Shared>>, rx: mpsc::Receiver<Cmd>) {
    let mut last_state: Option<srun::NetState> = None;
    let mut fail: u64 = 0;
    let mut next_check = 0u128;
    // DNS 修复周期自检: 启动 60s 后首检, 之后每 6h(学校换 IP 的自动跟进)
    let mut next_dns = now_ms() + 60_000;
    loop {
        // 1) 消费 UI 命令
        match rx.try_recv() {
            Ok(Cmd::Login) => {
                let cfg = {
                    let mut g = shared.lock().unwrap();
                    g.manual_offline = false; // 用户显式要求连接 → 解除暂停
                    g.cfg.clone()
                };
                ensure_wifi(&cfg);
                let _ = do_login(&cfg);
                // 登录后立即探测刷新状态(不等下一周期)
                let st = probe(&cfg.server);
                set_status(status_of(st));
                fail = if st == srun::NetState::Authenticated { 0 } else { fail + 1 };
                // 不写 last_state: 让下一周期把「已连接」的恢复过程记进日志
            }
            Ok(Cmd::Logout) => {
                let cfg = shared.lock().unwrap().cfg.clone();
                let c = client_from_cfg(&cfg);
                match c.logout() {
                    Ok(e) => push_log(&format!("已注销 ({})", e)),
                    Err(e) => push_log(&format!("注销异常: {}", e)),
                }
                // 手动断开 = 用户不想联网: 暂停自动重连, 点[连接]或保存设置才恢复
                shared.lock().unwrap().manual_offline = true;
                push_log("⏸ 已暂停自动重连(点击[连接]或保存设置恢复)");
                set_status(Status::Offline);
                last_state = None;
            }
            Ok(Cmd::Check) => {
                let cfg = shared.lock().unwrap().cfg.clone();
                let st = probe(&cfg.server);
                set_status(status_of(st));
                push_log(match st {
                    srun::NetState::Authenticated => "当前: 在线(校园网已认证)",
                    srun::NetState::NeedLogin => "当前: 校园网未认证",
                    srun::NetState::OtherNet => "当前: 其他网络在线(非校园网)",
                    srun::NetState::NoNet => "当前: 无网络",
                });
                last_state = Some(st);
            }
            Ok(Cmd::Reload) => {
                let mut g = shared.lock().unwrap();
                g.cfg = config::load();
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(_) => break,
        }
        // 2) 周期探测与自动维护
        if now_ms() >= next_check {
            let (iv, cfg, manual) = {
                let g = shared.lock().unwrap();
                (g.cfg.check_interval.max(5), g.cfg.clone(), g.manual_offline)
            };
            let backoff = std::cmp::min(180, iv * (fail + 1));
            next_check = now_ms() + backoff as u128 * 1000;

            let st = probe(&cfg.server);
            if last_state != Some(st) {
                push_log(match st {
                    srun::NetState::Authenticated => "✓ 校园网已连接",
                    srun::NetState::NeedLogin => "⚠ 在校园网, 尚未认证",
                    srun::NetState::OtherNet => "ℹ 其他网络已联网, 跳过校园网登录",
                    srun::NetState::NoNet => "⚠ 无网络连接",
                });
                last_state = Some(st);
            }
            match st {
                srun::NetState::Authenticated => {
                    set_status(Status::Online);
                    fail = 0;
                    if manual {
                        shared.lock().unwrap().manual_offline = false;
                        push_log("检测到已在线(可能浏览器手动登录过), 恢复自动维护");
                    }
                }
                srun::NetState::OtherNet => {
                    set_status(Status::OtherNet);
                    fail = 0;
                }
                srun::NetState::NeedLogin | srun::NetState::NoNet => {
                    if manual {
                        // 用户手动断开后: 只展示状态, 绝不自动登录
                        set_status(Status::Offline);
                    } else {
                        ensure_wifi(&cfg); // 断网先确保连上目标 WiFi(失败不阻塞: 有线用户不受影响)
                        // 门户不可达时登录注定失败(get_challenge 连的就是它), 不白发请求
                        if probe(&cfg.server) == srun::NetState::NeedLogin {
                            let outcome = do_login(&cfg);
                            // 立即复查刷新状态(不等下一周期); rad_user_info 权威探针毫秒级反映
                            let st2 = probe(&cfg.server);
                            if st2 == srun::NetState::Authenticated {
                                fail = 0;
                            } else {
                                match outcome {
                                    // 服务器已受理但探测暂未跟上: 5 秒短跟进, 不进长退避
                                    srun::LoginOutcome::Ok => {
                                        fail = 0;
                                        next_check = now_ms() + 5_000;
                                    }
                                    // 会话残留窗口(清场重试已做仍败): 10 秒等门户状态收敛再试
                                    srun::LoginOutcome::LoginError(_) => {
                                        fail += 1;
                                        next_check = now_ms() + 10_000;
                                    }
                                    srun::LoginOutcome::Failed(_) => fail += 1,
                                }
                            }
                            set_status(status_of(st2));
                        } else {
                            fail += 1;
                        }
                        // 不写 last_state: 让下一周期把状态变化记进日志(否则恢复过程静默)
                    }
                }
            }
        }
        // 3) DNS 修复周期自检(仅勾选时; 6h 一次, 健康=零动作)
        if now_ms() >= next_dns {
            next_dns = now_ms() + 6 * 3600 * 1000;
            let enabled = shared.lock().unwrap().cfg.dns_fix;
            if enabled {
                if let Some(msg) = crate::dnsfix::periodic_check() {
                    push_log(&msg);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// 关机/注销时提前退出登录(异步线程, 只发一次)
static SHUTDOWN_LOGOUT_DONE: AtomicBool = AtomicBool::new(false);

fn fire_shutdown_logout() {
    if SHUTDOWN_LOGOUT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let cfg = SHARED
        .get()
        .and_then(|s| s.lock().ok())
        .map(|g| g.cfg.clone());
    std::thread::spawn(move || {
        let Some(cfg) = cfg else { return };
        if cfg.username.is_empty() {
            return;
        }
        push_log("🔌 检测到系统关机/注销, 退出登录中…");
        match client_from_cfg(&cfg).logout() {
            Ok(e) => push_log(&format!("已注销 ({})", e)),
            Err(e) => push_log(&format!("注销失败(网络可能已断开): {}", e)),
        }
    });
}

/// 断网重连前的 WiFi 保障: 未连接目标 SSID 则自动连接(仅当已配置 SSID)
fn ensure_wifi(cfg: &Config) {
    if cfg.wifi_ssid.trim().is_empty() {
        return;
    }
    match wifi::ensure(&cfg.wifi_ssid) {
        Ok(false) => {
            push_log(&format!("📶 WiFi 已自动连接 {}", cfg.wifi_ssid));
            std::thread::sleep(std::time::Duration::from_secs(3)); // 等关联+DHCP
        }
        Ok(true) => {}
        Err(e) => push_log(&format!("⚠ WiFi: {}", e)),
    }
}

fn do_login(cfg: &Config) -> srun::LoginOutcome {
    if cfg.username.is_empty() || cfg.password.is_empty() {
        push_log("⚠ 尚未填写账号/密码, 请填写后点[保存设置]");
        return srun::LoginOutcome::Failed("未配置账号".into());
    }
    set_status(Status::Busy);
    let c = client_from_cfg(cfg);
    let r = c.login_auto(|m| push_log(m));
    match &r {
        srun::LoginOutcome::Ok => push_log(&format!("✓ 登录成功 ({})", cfg.domain)),
        srun::LoginOutcome::LoginError(e) => push_log(&format!("✗ 登录失败(会话残留): {}", e)),
        srun::LoginOutcome::Failed(e) => push_log(&format!("✗ 登录失败: {}", e)),
    }
    r
}

// ------------------------------------------------------------------ //
//  进程私有内存（与任务管理器/GetProcessMemoryInfo 的 PagefileUsage 一致）
// ------------------------------------------------------------------ //
fn private_mb() -> f64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            pmc.PagefileUsage as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
}

// ------------------------------------------------------------------ //
//  UI 响应式模型（全部在 UI 线程，Rc 共享）
// ------------------------------------------------------------------ //
#[derive(Clone)]
struct Ui(Rc<UiInner>);

impl Deref for Ui {
    type Target = UiInner;
    fn deref(&self) -> &UiInner {
        &self.0
    }
}

struct UiInner {
    // 表单信号（与输入框/下拉框/复选框双向绑定）
    f_user: Signal<String>,
    f_pwd: Signal<String>,
    f_server: Signal<String>,
    f_interval: Signal<String>,
    f_wifi: Signal<String>,
    f_domain: Signal<usize>,
    f_auto: Signal<bool>,
    f_guard: Signal<bool>,
    f_dns: Signal<bool>,
    // 关于对话框
    about_open: Signal<bool>,
    // 状态卡文字（只在状态/介质/手动断开/保存设置变化时写）
    status_text: Signal<String>,
    status_sub: Signal<String>,
    // 后台状态快照（供自绘控件读取）
    status: Cell<Status>,
    medium: Cell<crate::netinfo::Medium>,
    manual: Cell<bool>,
    // 已同步的日志版本
    log_seen_rev: Cell<u64>,
    // 进程私有内存（MB）
    mem_mb: Cell<f64>,
    // 当前界面缩放比例（1.0–1.75，默认 1.5）与缩放文字（100%–175%）
    scale: Cell<f32>,
    zoom_text: Signal<String>,
}

/// 界面缩放档位（100%–175%，默认 150%；最高档受 10 MB 内存预算约束）
const ZOOM_LEVELS: [f32; 4] = [1.0, 1.25, 1.5, 1.75];

fn status_colors(st: Status) -> (u32, u32) {
    match st {
        Status::Online => (C_ONLINE, 0xD9F0E3),
        Status::Offline => (C_OFFLINE, 0xF7DBD7),
        Status::Busy => (C_BUSY, 0xFBEBCB),
        Status::OtherNet => (C_OTHER, 0xDCE7FB),
    }
}

fn status_icon_idx(st: Status) -> usize {
    match st {
        Status::Online => 1,
        Status::Offline => 2,
        Status::Busy => 3,
        Status::OtherNet => 4,
    }
}

fn tray_status_text(ui: &Ui) -> &'static str {
    match ui.status.get() {
        Status::Online => match ui.medium.get() {
            crate::netinfo::Medium::Wired => "已连接(有线)",
            crate::netinfo::Medium::Wireless => "已连接(无线)",
            crate::netinfo::Medium::Unknown => "已连接",
        },
        Status::Busy => "连接中…",
        Status::OtherNet => "其他网络在线",
        Status::Offline => {
            if ui.manual.get() {
                "已手动断开"
            } else {
                "未连接"
            }
        }
    }
}

/// 依据当前状态 + 配置账号刷新状态卡文字（信号仅在值变化时通知）
fn sync_status_signals(ui: &Ui) {
    let (user, domain) = SHARED
        .get()
        .and_then(|s| s.lock().ok().map(|g| (g.cfg.username.clone(), g.cfg.domain.clone())))
        .unwrap_or_default();
    let account = if user.is_empty() {
        "未填写账号".to_string()
    } else {
        format!("{}{}", user, domain)
    };
    let st = ui.status.get();
    let medium = ui.medium.get();
    let manual = ui.manual.get();
    let (title, sub) = match st {
        Status::Online => {
            let t = match medium {
                crate::netinfo::Medium::Wired => "已连接 · 有线",
                crate::netinfo::Medium::Wireless => "已连接 · 无线",
                crate::netinfo::Medium::Unknown => "已连接",
            };
            (t.to_string(), format!("{} · 后台监控中", account))
        }
        Status::Busy => ("连接中…".to_string(), "正在向校园网门户认证…".to_string()),
        Status::OtherNet => (
            "其他网络在线".to_string(),
            "当前为其他网络，跳过校园网登录".to_string(),
        ),
        Status::Offline => {
            if manual {
                (
                    "已手动断开".to_string(),
                    "自动重连已暂停，点「连接」恢复".to_string(),
                )
            } else if user.is_empty() {
                (
                    "未连接".to_string(),
                    "尚未填写账号密码，点「保存设置」".to_string(),
                )
            } else {
                (
                    "未连接".to_string(),
                    format!("{} · 等待自动登录", account),
                )
            }
        }
    };
    ui.status_text.set(title);
    ui.status_sub.set(sub);
}

// ------------------------------------------------------------------ //
//  自绘控件：状态圆点
// ------------------------------------------------------------------ //
struct StatusDot {
    ui: Ui,
}

impl StatusDot {
    fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

impl Widget for StatusDot {
    fn measure(&self, _avail: Size, _style: &Style, _text: &mut dyn TextEngine) -> Size {
        Size::new(22, 22)
    }

    fn paint(
        &self,
        bounds: Rect,
        _content: Rect,
        _focused: bool,
        _enabled: bool,
        canvas: &mut dyn Canvas,
        _style: &Style,
    ) {
        let (main, soft) = status_colors(self.ui.status.get());
        let cx = bounds.x as f32 + bounds.w as f32 / 2.0;
        let cy = bounds.y as f32 + bounds.h as f32 / 2.0;
        canvas.fill_circle(cx, cy, 9.5, &paint(soft));
        canvas.fill_circle(cx, cy, 5.6, &paint(main));
    }
}

// ------------------------------------------------------------------ //
//  自绘控件：底部状态栏（模式 · 账号 · 线路 | 内存 · windui 版本）
// ------------------------------------------------------------------ //
struct StatusBar {
    ui: Ui,
}

impl StatusBar {
    fn new(ui: Ui) -> Self {
        Self { ui }
    }
}

fn elide(canvas: &mut dyn Canvas, text: &str, ts: &TextStyle, max_w: f32) -> String {
    if max_w <= 4.0 {
        return String::new();
    }
    if canvas.text_advance(text, ts) <= max_w {
        return text.to_string();
    }
    let ell = "…";
    let ell_w = canvas.text_advance(ell, ts);
    let mut out = String::new();
    let mut w = 0.0f32;
    for ch in text.chars() {
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        let cw = canvas.text_advance(s, ts);
        if w + cw + ell_w > max_w {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

impl Widget for StatusBar {
    fn measure(&self, avail: Size, _style: &Style, _text: &mut dyn TextEngine) -> Size {
        Size::new(avail.w.max(300), 34)
    }

    fn paint(
        &self,
        bounds: Rect,
        _content: Rect,
        _focused: bool,
        _enabled: bool,
        canvas: &mut dyn Canvas,
        _style: &Style,
    ) {
        canvas.fill_round_rect(
            bounds.x as f32,
            bounds.y as f32,
            bounds.w as f32,
            bounds.h as f32,
            11.0,
            &paint(C_WHITE),
        );
        canvas.stroke_round_rect(
            bounds.x as f32 + 0.5,
            bounds.y as f32 + 0.5,
            bounds.w as f32 - 1.0,
            bounds.h as f32 - 1.0,
            11.0,
            1.0,
            &paint(C_CARD_BORDER),
        );

        let (main, _) = status_colors(self.ui.status.get());
        let cy = bounds.y as f32 + bounds.h as f32 / 2.0;
        canvas.fill_circle(bounds.x as f32 + 16.0, cy, 3.6, &paint(main));

        let ts = TextStyle::new(11.5).with_weight(500);
        let ts_b = TextStyle::new(11.5).with_weight(600);

        let mem_mb = private_mb();
        let right_text = format!(
            "缩放 {:.0}%  ·  内存 {:.1} MB  ·  windui {}",
            self.ui.scale.get() * 100.0,
            mem_mb,
            windui::VERSION
        );
        let right_w = canvas.text_advance(&right_text, &ts) as i32;
        let right_x = bounds.right() - 14 - right_w;
        canvas.draw_text(
            &right_text,
            Rect::new(right_x, bounds.y, right_w + 4, bounds.h),
            color(C_MUTED),
            Align::Start,
            &ts,
        );

        let mode = if self.ui.manual.get() {
            "已暂停自动重连"
        } else {
            "后台监控运行中"
        };
        let user = self.ui.f_user.get();
        let account = if user.trim().is_empty() {
            "未填写账号".to_string()
        } else {
            format!("{}{}", user.trim(), DOMAINS[self.ui.f_domain.get().min(4)])
        };
        let line = DOMAIN_SHORT[self.ui.f_domain.get().min(4)];
        let left_text = format!("{}  ·  {}  ·  {}", mode, account, line);
        let left_x = bounds.x + 27;
        let max_w = (right_x - 14 - left_x).max(10) as f32;
        let shown = elide(canvas, &left_text, &ts_b, max_w);
        canvas.draw_text(
            &shown,
            Rect::new(left_x, bounds.y, max_w as i32, bounds.h),
            color(C_SUBTEXT),
            Align::Start,
            &ts_b,
        );
    }
}

// ------------------------------------------------------------------ //
//  自绘控件：运行日志视图（等宽字体 / 按需裁剪 / 滚轮 + 滚动条）
// ------------------------------------------------------------------ //
const LOG_LINE_H: i32 = 18;
const LOG_FONT_SIZE: f32 = 11.0;

struct LogRow {
    text: String,
    color: u32,
}

struct LogCache {
    rev: u64,
    lines: Vec<String>,
    rows: Vec<LogRow>,
    rows_rev: u64,
    rows_w: i32,
}

struct LogView {
    cache: RefCell<LogCache>,
    scroll: Cell<i32>,
    follow: Cell<bool>,
    view_h: Cell<i32>,
    view_rect: Cell<Rect>,
    drag: Cell<bool>,
    drag_off: Cell<i32>,
    sb_thumb: Cell<Rect>,
}

impl LogView {
    fn new() -> Self {
        Self {
            cache: RefCell::new(LogCache {
                rev: 0,
                lines: Vec::new(),
                rows: Vec::new(),
                rows_rev: u64::MAX,
                rows_w: 0,
            }),
            scroll: Cell::new(0),
            follow: Cell::new(true),
            view_h: Cell::new(0),
            view_rect: Cell::new(Rect::new(0, 0, 0, 0)),
            drag: Cell::new(false),
            drag_off: Cell::new(0),
            sb_thumb: Cell::new(Rect::new(0, 0, 0, 0)),
        }
    }

    /// 日志版本变化时重新切行（只在锁内复制一份文本，切行在锁外做）
    fn refresh_cache(&self) -> bool {
        let (rev, text) = match SHARED.get() {
            Some(s) => match s.lock() {
                Ok(g) => {
                    if g.log_rev == self.cache.borrow().rev {
                        return false;
                    }
                    (g.log_rev, g.log_text.clone())
                }
                Err(_) => return false,
            },
            None => return false,
        };
        let lines: Vec<String> = text.lines().map(display_line).collect();
        let mut c = self.cache.borrow_mut();
        c.lines = lines;
        c.rev = rev;
        true
    }

    fn max_scroll(&self) -> i32 {
        let n = self.cache.borrow().rows.len() as i32;
        let vh = self.view_h.get();
        (n * LOG_LINE_H - vh).max(0)
    }
}

/// 把逻辑行按可用宽度软换行成显示行（只对超宽行逐字符测量，普通行整行测一次）
fn wrap_log_rows(canvas: &mut dyn Canvas, lines: &[String], ts: &TextStyle, max_w: f32) -> Vec<LogRow> {
    let mut rows = Vec::with_capacity(lines.len());
    for line in lines {
        let c = log_line_color(line);
        if line.is_empty() || canvas.text_advance(line, ts) <= max_w {
            rows.push(LogRow {
                text: line.clone(),
                color: c,
            });
            continue;
        }
        let mut cur = String::new();
        let mut w = 0.0f32;
        for ch in line.chars() {
            let mut tmp = [0u8; 4];
            let s = ch.encode_utf8(&mut tmp);
            let cw = canvas.text_advance(s, ts);
            if w + cw > max_w && !cur.is_empty() {
                rows.push(LogRow {
                    text: std::mem::take(&mut cur),
                    color: c,
                });
                w = 0.0;
            }
            cur.push(ch);
            w += cw;
        }
        if !cur.is_empty() {
            rows.push(LogRow { text: cur, color: c });
        }
    }
    rows
}

/// 日志里的 emoji 在本机 DirectWrite 等宽字体下可能缺字，显示时替换成稳妥的文字记号
fn display_line(line: &str) -> String {
    line.replace("📶 ", "WiFi ")
        .replace("🔌 ", "关机 ")
        .replace("🛡 ", "守护 ")
        .replace("⏸ ", "暂停 ")
        .replace("🔄 ", "刷新 ")
}

fn log_line_color(line: &str) -> u32 {
    if line.contains('✓') {
        C_ONLINE
    } else if line.contains('✗') || line.contains("失败") || line.contains("异常") {
        0xB42318
    } else if line.contains('⚠') {
        0xB45309
    } else if line.contains('ℹ') || line.contains("线路已切换") || line.contains("当前:") {
        C_ACCENT
    } else {
        0x334155
    }
}

impl Widget for LogView {
    fn measure(&self, avail: Size, _style: &Style, _text: &mut dyn TextEngine) -> Size {
        Size::new(avail.w.max(200), 200)
    }

    fn paint(
        &self,
        bounds: Rect,
        _content: Rect,
        _focused: bool,
        _enabled: bool,
        canvas: &mut dyn Canvas,
        _style: &Style,
    ) {
        canvas.fill_round_rect(
            bounds.x as f32,
            bounds.y as f32,
            bounds.w as f32,
            bounds.h as f32,
            9.0,
            &paint(C_LOG_BG),
        );
        canvas.stroke_round_rect(
            bounds.x as f32 + 0.5,
            bounds.y as f32 + 0.5,
            bounds.w as f32 - 1.0,
            bounds.h as f32 - 1.0,
            9.0,
            1.0,
            &paint(C_LINE),
        );

        let pad_x = 12;
        let pad_y = 8;
        let vx = bounds.x + pad_x;
        let vy = bounds.y + pad_y;
        let vw = bounds.w - pad_x * 2;
        let vh = bounds.h - pad_y * 2;
        if vw <= 20 || vh <= LOG_LINE_H {
            return;
        }
        self.view_h.set(vh);
        self.view_rect.set(Rect::new(vx, vy, vw, vh));
        self.refresh_cache();

        let ts = TextStyle {
            family: Some("Consolas"),
            size: LOG_FONT_SIZE,
            weight: 400,
            italic: false,
            line_height: None,
        };

        let text_w = (vw - 10).max(20);

        // 显示行缓存：日志版本或可用宽度变化时重建软换行结果
        {
            let mut c = self.cache.borrow_mut();
            if c.rows_rev != c.rev || c.rows_w != text_w {
                let lines = std::mem::take(&mut c.lines);
                let rows = wrap_log_rows(canvas, &lines, &ts, text_w as f32);
                c.lines = lines;
                c.rows = rows;
                c.rows_rev = c.rev;
                c.rows_w = text_w;
            }
        }

        let max_scroll = self.max_scroll();
        if self.follow.get() {
            self.scroll.set(max_scroll);
        } else {
            let cur = self.scroll.get().clamp(0, max_scroll);
            self.scroll.set(cur);
        }
        let scroll = self.scroll.get();

        let cache = self.cache.borrow();
        if cache.rows.is_empty() {
            canvas.draw_text(
                "暂无日志",
                Rect::new(vx, vy, vw, vh),
                color(C_MUTED),
                Align::Center,
                &ts,
            );
            return;
        }

        // 只绘制可见行
        canvas.save();
        canvas.clip_rect(Rect::new(vx, vy, vw, vh));
        let first = (scroll / LOG_LINE_H).max(0) as usize;
        let y_off = scroll % LOG_LINE_H;
        let mut y = vy + y_off;
        for row in cache.rows.iter().skip(first) {
            if y >= vy + vh {
                break;
            }
            canvas.draw_text(
                &row.text,
                Rect::new(vx, y, text_w, LOG_LINE_H),
                color(row.color),
                Align::Start,
                &ts,
            );
            y += LOG_LINE_H;
        }
        canvas.restore();

        // 滚动条（内容超出时显示）
        if max_scroll > 0 {
            let total_h = cache.rows.len() as f32 * LOG_LINE_H as f32;
            let track_x = bounds.right() - 9;
            let track_y = vy;
            let track_h = vh;
            let thumb_h = ((track_h as f32 * vh as f32) / total_h).round().max(24.0) as i32;
            let thumb_h = thumb_h.min(track_h);
            let travel = (track_h - thumb_h).max(1);
            let thumb_y = track_y + ((scroll as f32 / max_scroll as f32) * travel as f32).round() as i32;
            canvas.fill_round_rect(
                track_x as f32,
                track_y as f32,
                4.0,
                track_h as f32,
                2.0,
                &paint(0xDCE6F2),
            );
            let thumb_color = if self.drag.get() { C_ACCENT } else { 0xA9BAD1 };
            canvas.fill_round_rect(
                track_x as f32,
                thumb_y as f32,
                4.0,
                thumb_h as f32,
                2.0,
                &paint(thumb_color),
            );
            self.sb_thumb.set(Rect::new(track_x, thumb_y, 4, thumb_h));
        } else {
            self.sb_thumb.set(Rect::new(0, 0, 0, 0));
        }
    }

    fn on_event(&mut self, ctx: &mut EventCtx, ev: &Event) -> bool {
        let Event::Pointer(p) = ev else {
            return false;
        };
        match p.kind {
            PointerKind::Wheel(delta) => {
                let max_scroll = self.max_scroll();
                if max_scroll <= 0 || delta == 0 {
                    return false;
                }
                let cur = self.scroll.get();
                let step = (delta as f32 / 120.0 * 3.0 * LOG_LINE_H as f32).round() as i32;
                let step = if delta > 0 { step.max(LOG_LINE_H) } else { step.min(-LOG_LINE_H) };
                let next = (cur - step).clamp(0, max_scroll);
                if next != cur {
                    self.scroll.set(next);
                    self.follow.set(next >= max_scroll - 1);
                    ctx.mark_dirty();
                }
                true
            }
            PointerKind::Down if p.button == MouseButton::Left => {
                let thumb = self.sb_thumb.get();
                if thumb.w > 0 && thumb.contains(p.pos) {
                    self.drag.set(true);
                    self.drag_off.set(p.pos.y - thumb.y);
                    ctx.capture();
                    ctx.mark_dirty();
                    return true;
                }
                false
            }
            PointerKind::Move if self.drag.get() => {
                let max_scroll = self.max_scroll();
                if max_scroll <= 0 {
                    return false;
                }
                let vr = self.view_rect.get();
                let thumb = self.sb_thumb.get();
                let travel = (vr.h - thumb.h).max(1);
                let rel = (p.pos.y - self.drag_off.get() - vr.y).clamp(0, travel);
                let next = ((rel as f32 / travel as f32) * max_scroll as f32).round() as i32;
                self.scroll.set(next.clamp(0, max_scroll));
                self.follow.set(next >= max_scroll - 1);
                ctx.mark_dirty();
                true
            }
            PointerKind::Up if p.button == MouseButton::Left && self.drag.get() => {
                self.drag.set(false);
                ctx.release_capture();
                ctx.mark_dirty();
                true
            }
            PointerKind::Leave if self.drag.get() => {
                self.drag.set(false);
                ctx.release_capture();
                true
            }
            _ => false,
        }
    }
}

// ------------------------------------------------------------------ //
//  界面搭建
// ------------------------------------------------------------------ //
fn app_theme() -> Theme {
    let mut t = Theme::default();
    t.palette.bg = color(C_BG);
    t.palette.surface = color(C_WHITE);
    t.palette.surface_alt = color(C_TAB_BG);
    t.palette.border = color(C_CARD_BORDER);
    t.palette.divider = color(C_LINE);
    t.palette.text = color(C_TEXT);
    t.palette.text_muted = color(C_SUBTEXT);
    t.palette.text_subtle = color(C_MUTED);
    t
}

fn field_label(text: &str, w: i32) -> Element {
    Element::label(text.to_string())
        .font_size(12.5)
        .font_weight(500)
        .fg(color(C_SUBTEXT))
        .width(w)
}

fn card(title: &str, right: Option<Element>, body: Vec<Element>) -> Element {
    let mut head = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(8)
        .child(Element::leaf().size(4, 14).corner(2.0).bg(color(C_ACCENT)))
        .child(
            Element::label(title.to_string())
                .font_size(13.5)
                .font_weight(700)
                .fg(color(C_TEXT)),
        )
        .child(Element::flex_spacer());
    if let Some(r) = right {
        head = head.child(r);
    }
    let mut col = Element::col()
        .width_match()
        .bg(color(C_WHITE))
        .corner(14.0)
        .border(color(C_CARD_BORDER), 1)
        .padding_edges(Insets::new(14, 12, 14, 13))
        .spacing(10)
        .child(head);
    for b in body {
        col = col.child(b);
    }
    col
}

/// 线路选择联动物理网络: 移动无线(@yd) → WiFi; 移动有线(@ydyx) → 以太网。
/// 已在目标介质时切网卡零动作(不弹提权); 用户手动点[连接]/改线路(announce=true)仍会立即触发登录。
/// 需要切换时后台线程执行, 完成后未认证立即触发登录。
fn spawn_medium_switch(target: crate::netinfo::Medium, domain: &str, announce: bool) {
    let zh = match target {
        crate::netinfo::Medium::Wired => "有线(以太网)",
        crate::netinfo::Medium::Wireless => "无线(WiFi)",
        crate::netinfo::Medium::Unknown => return,
    };
    let cur = crate::media::active_medium();
    if cur == target {
        if announce {
            push_log(&format!("ℹ 当前已经在{}网络", zh));
            // 物理网络已就位也要登录：否则手动[断开]后在 @yd/@ydyx 上点[连接]会没反应
            if let Some(tx) = CMD_TX.get() {
                let _ = tx.send(Cmd::Login);
            }
        }
        return;
    }
    let domain = domain.to_string();
    std::thread::spawn(move || {
        push_log(&format!("🔄 线路 {} → 切换物理网络: {}", domain, zh));
        let _guard = MEDIA_SWITCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match crate::media::switch(target) {
            Ok(true) => push_log(&format!("✓ 已切换到{}网络", zh)),
            Ok(false) => {}
            Err(e) => {
                push_log(&format!("⚠ 切换{}网络失败: {}", zh, e));
                return;
            }
        }
        // 切换介质后出口 IP 已变: 未认证则立刻登录(不等下个检测周期)
        let server = SHARED
            .get()
            .and_then(|s| s.lock().ok().map(|g| g.cfg.server.clone()))
            .unwrap_or_default();
        if !server.is_empty() && srun::probe(&server).0 == srun::NetState::NeedLogin {
            if let Some(tx) = CMD_TX.get() {
                let _ = tx.send(Cmd::Login);
            }
        }
    });
}

fn on_connect(ui: &Ui, ctx: &mut EventCtx) {
    // 线路以界面当前所选为准: 只改下拉框不点[保存设置]时也立即生效
    let sel = ui.f_domain.get().min(DOMAINS.len() - 1);
    let d = DOMAINS[sel];
    let changed = SHARED
        .get()
        .and_then(|s| s.lock().ok())
        .map(|mut g| {
            if g.cfg.domain != d {
                g.cfg.domain = d.to_string();
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    if changed {
        // 落盘用 shared 里的完整 cfg, 不读界面其他输入框(避免存进未完成的编辑)
        let snapshot = SHARED
            .get()
            .and_then(|s| s.lock().ok().map(|g| g.cfg.clone()));
        if let Some(cfg) = snapshot {
            let _ = config::save(&cfg);
        }
        push_log(&format!("线路已切换: {}", d));
    }
    // 线路联动物理网络: 移动无线(@yd) → WiFi, 移动有线(@ydyx) → 以太网
    if let Some(target) = crate::media::target_for_domain(d) {
        spawn_medium_switch(target, d, true);
    } else if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(Cmd::Login);
    }
    sync_status_signals(ui);
    ctx.mark_dirty_all();
}

fn on_disconnect(ctx: &mut EventCtx) {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(Cmd::Logout);
    }
    ctx.mark_dirty_all();
}

fn on_check(ctx: &mut EventCtx) {
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.send(Cmd::Check);
    }
    ctx.mark_dirty_all();
}

fn on_save(ui: &Ui, ctx: &mut EventCtx) {
    let user = ui.f_user.get();
    let pwd = ui.f_pwd.get();
    let server = ui.f_server.get();
    let interval: u64 = ui.f_interval.get().trim().parse().unwrap_or(20);
    let domain = DOMAINS[ui.f_domain.get().min(DOMAINS.len() - 1)].to_string();
    let wifi_ssid = ui.f_wifi.get().trim().to_string();
    let guard = ui.f_guard.get();
    let dns_fix = ui.f_dns.get();
    let cfg = Config {
        server: if server.is_empty() {
            "172.16.245.50".into()
        } else {
            server
        },
        ac_id: "1".into(),
        username: user,
        password: pwd,
        domain,
        check_interval: interval,
        wifi_ssid,
        guard,
        dns_fix,
        ui_scale: ui.scale.get(),
    };
    let _ = config::save(&cfg);
    let mut was_manual = false;
    if let Some(s) = SHARED.get() {
        if let Ok(mut g) = s.lock() {
            g.cfg = cfg.clone();
            was_manual = g.manual_offline;
            // 保存设置 = 用户要它正常工作, 解除手动暂停
            g.manual_offline = false;
        }
    }
    if was_manual {
        push_log("已恢复自动重连");
    }
    // 开机自启复选框
    crate::autostart::set(ui.f_auto.get());
    push_log("✓ 设置已保存");
    push_log(&format!(
        "开机自启: {}",
        if crate::autostart::enabled() { "已启用" } else { "未启用" }
    ));
    // 进程守护即时生效(勾选=幂等孵化, 取消=立即击杀看门狗)
    if guard {
        crate::guard::spawn(false);
    } else {
        crate::guard::stop();
    }
    // 校园邮箱 DNS 修复（需提权 / 查公网 IP / 写 hosts，放到后台线程避免卡住界面）
    if dns_fix {
        push_log("DNS修复: 查询学校公网 IP 中…");
        std::thread::spawn(|| match crate::dnsfix::apply() {
            Ok(ip) => push_log(&format!("✓ DNS修复生效: mail.swpu.edu.cn → {} (解析已验证)", ip)),
            Err(e) => push_log(&format!("⚠ DNS修复失败: {} (hosts 未改动)", e)),
        });
    } else if crate::dnsfix::has_block() {
        std::thread::spawn(|| match crate::dnsfix::remove() {
            Ok(()) => push_log("✓ DNS修复已移除, mail.swpu.edu.cn 恢复系统默认解析"),
            Err(e) => push_log(&format!("⚠ DNS修复移除失败: {}", e)),
        });
    }
    sync_status_signals(ui);
    ctx.toast_ok("设置已保存");
    ctx.mark_dirty_all();
}

fn build_title_bar(ui: &Ui) -> Element {
    let ui_about = ui.clone();
    let about_btn = Element::button("关于")
        .small()
        .neutral()
        .outline_soft()
        .corner(8.0)
        .tooltip("版本与内存优化说明")
        .on_click(move |ctx| {
            ui_about.about_open.set(true);
            ctx.mark_layout_dirty();
            ctx.mark_dirty_all();
        });

    Element::row()
        .width_match()
        .height(48)
        .padding_edges(Insets::new(14, 0, 8, 0))
        .cross(Align::Stretch)
        .window_drag()
        .child(
            Element::row()
                .cross(Align::Center)
                .spacing(9)
                .child(
                    Element::image_bytes(include_bytes!("../app-icon-64.png"))
                        .width(24)
                        .height(24),
                )
                .child(
                    Element::label("校园网自动登录")
                        .font_size(15.0)
                        .font_weight(700)
                        .fg(color(C_TEXT)),
                )
                .child(
                    Element::label("SWPU · Srun")
                        .font_size(10.0)
                        .font_weight(700)
                        .fg(color(C_ACCENT))
                        .padding_xy(7, 2)
                        .bg(color(C_ACCENT_SOFT))
                        .corner(6.0),
                ),
        )
        .child(
            Element::row()
                .padding_edges(Insets::new(10, 0, 0, 0))
                .cross(Align::Center)
                .spacing(4)
                .child(about_btn),
        )
        .child(Element::flex_spacer())
        .child(
            Element::row()
                .padding_edges(Insets::new(0, 0, 4, 0))
                .cross(Align::Center)
                .child(Element::window_button(WindowButtonKind::Minimize))
                .child(Element::window_button(WindowButtonKind::Close)),
        )
}

fn build_hero(ui: &Ui) -> Element {
    let ui_conn = ui.clone();
    let btn_conn = Element::button("连接")
        .corner(9.0)
        .tooltip("立即登录校园网（线路以当前下拉框所选为准）")
        .on_click(move |ctx| on_connect(&ui_conn, ctx));
    let btn_disc = Element::button("断开")
        .neutral()
        .outline_soft()
        .corner(9.0)
        .tooltip("注销并暂停自动重连")
        .on_click(on_disconnect);
    let btn_check = Element::button("立即检测")
        .neutral()
        .outline_soft()
        .corner(9.0)
        .tooltip("立刻探测一次校园网状态")
        .on_click(on_check);

    Element::row()
        .width_match()
        .bg(color(C_WHITE))
        .corner(14.0)
        .border(color(C_CARD_BORDER), 1)
        .padding_edges(Insets::new(16, 14, 14, 14))
        .cross(Align::Center)
        .spacing(10)
        .child(
            Element::leaf()
                .widget(StatusDot::new(ui.clone()))
                .size(22, 22),
        )
        .child(
            Element::col()
                .weight(1.0)
                .spacing(2)
                .child(
                    Element::label(TextContent::from(ui.status_text.clone()))
                        .font_size(19.0)
                        .font_weight(700)
                        .fg(color(C_TEXT)),
                )
                .child(
                    Element::label(TextContent::from(ui.status_sub.clone()))
                        .font_size(11.5)
                        .fg(color(C_SUBTEXT)),
                ),
        )
        .child(
            Element::row()
                .cross(Align::Center)
                .spacing(6)
                .child(btn_conn)
                .child(btn_disc)
                .child(btn_check),
        )
}

fn build_account_card(ui: &Ui) -> Element {
    let row1 = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(10)
        .child(field_label("账号", 36))
        .child(
            Element::text_input(ui.f_user.clone(), "学号 / 工号")
                .weight(1.0)
                .tooltip("校园网登录账号（学号/工号）"),
        )
        .child(field_label("密码", 36))
        .child(
            Element::text_input(ui.f_pwd.clone(), "密码")
                .password()
                .reveal_toggle()
                .weight(1.0)
                .tooltip("校园网登录密码（点击右侧眼睛可显示明文）"),
        );

    let row2 = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(10)
        .child(field_label("线路", 36))
        .child(
            Element::dropdown(DOMAIN_NAMES.to_vec(), ui.f_domain.clone())
                .width(148)
                .tooltip("运营商线路：选「移动无线」自动切到 WiFi；选「移动有线」自动切到网线；其余仅改后缀"),
        )
        .child(field_label("服务器", 44))
        .child(
            Element::text_input(ui.f_server.clone(), "172.16.245.50")
                .weight(1.0)
                .tooltip("认证服务器地址（默认 172.16.245.50）"),
        );

    card("账号与线路", None, vec![row1, row2])
}

fn build_monitor_card(ui: &Ui) -> Element {
    let ui_save = ui.clone();
    let save_btn = Element::button("保存设置")
        .small()
        .corner(8.0)
        .tooltip("保存配置并立即生效（守护 / DNS 修复即时应用）")
        .on_click(move |ctx| on_save(&ui_save, ctx));

    let row1 = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(10)
        .child(field_label("间隔(秒)", 62))
        .child(
            Element::text_input(ui.f_interval.clone(), "20")
                .width(60)
                .tooltip("后台检测间隔（秒，最小按 5 秒生效）"),
        )
        .child(field_label("WiFi 名称", 66))
        .child(
            Element::text_input(ui.f_wifi.clone(), "留空 = 不自动连 WiFi")
                .weight(1.0)
                .tooltip("断网时自动连接的 WiFi SSID；留空表示不自动连接 WiFi"),
        );

    let row2 = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(14)
        .child(
            Element::checkbox("开机自启（登录时）", ui.f_auto.clone())
                .font_size(12.5)
                .tooltip("登录 Windows 时自动启动并在托盘中静默运行"),
        )
        .child(
            Element::checkbox("进程守护（异常重启）", ui.f_guard.clone())
                .font_size(12.5)
                .tooltip("异常退出（非手动关闭/非关机）后由看门狗自动重启"),
        )
        .child(
            Element::checkbox("校园邮箱 DNS 修复", ui.f_dns.clone())
                .font_size(12.5)
                .tooltip("把 mail.swpu.edu.cn 公网 IP 固定进 hosts（需要一次管理员授权）"),
        );

    let ui_minus = ui.clone();
    let ui_plus = ui.clone();
    let row3 = Element::row()
        .width_match()
        .cross(Align::Center)
        .spacing(8)
        .child(field_label("界面缩放", 62))
        .child(
            Element::button("−")
                .small()
                .neutral()
                .outline_soft()
                .corner(8.0)
                .tooltip("缩小界面（Ctrl+-）")
                .on_click(move |ctx| on_zoom_step(&ui_minus, -1, ctx)),
        )
        .child(
            Element::label(TextContent::from(ui.zoom_text.clone()))
                .font_size(12.5)
                .font_weight(600)
                .fg(color(C_TEXT))
                .width(46),
        )
        .child(
            Element::button("+")
                .small()
                .neutral()
                .outline_soft()
                .corner(8.0)
                .tooltip("放大界面（Ctrl+=）")
                .on_click(move |ctx| on_zoom_step(&ui_plus, 1, ctx)),
        )
        .child(
            Element::label("默认 150% · 可调 100%–175% · Ctrl+= / Ctrl+- / Ctrl+0")
                .font_size(10.5)
                .fg(color(C_MUTED)),
        )
        .child(Element::flex_spacer());

    card("监控与自启", Some(save_btn), vec![row1, row2, row3])
}

fn build_log_card() -> Element {
    card(
        "运行日志",
        Some(
            Element::label("滚轮可回看历史")
                .font_size(10.5)
                .fg(color(C_MUTED)),
        ),
        vec![Element::leaf()
            .widget(LogView::new())
            .width_match()
            .weight(1.0)],
    )
    .weight(1.0)
}

fn build_about_dialog(ui: &Ui) -> Element {
    let ui_close = ui.clone();
    let ui_close2 = ui.clone();
    let close_btn = Element::button("知道了")
        .corner(9.0)
        .on_click(move |ctx| {
            ui_close.about_open.set(false);
            ctx.mark_layout_dirty();
            ctx.mark_dirty_all();
        });
    let x_btn = Element::icon_button("✕")
        .tooltip("关闭")
        .on_click(move |ctx| {
            ui_close2.about_open.set(false);
            ctx.mark_layout_dirty();
            ctx.mark_dirty_all();
        });

    let panel = Element::col()
        .width(468)
        .bg(color(C_WHITE))
        .corner(16.0)
        .border(color(C_CARD_BORDER), 1)
        .padding(22)
        .spacing(12)
        .child(
            Element::row()
                .width_match()
                .cross(Align::Center)
                .spacing(12)
                .child(
                    Element::image_bytes(include_bytes!("../app-icon-64.png"))
                        .width(42)
                        .height(42),
                )
                .child(
                    Element::col()
                        .weight(1.0)
                        .spacing(2)
                        .child(
                            Element::label("校园网自动登录 · windui 版")
                                .font_size(16.0)
                                .font_weight(700)
                                .fg(color(C_TEXT)),
                        )
                        .child(
                            Element::label(format!("Rust + windui {} · SWPU Srun 门户", windui::VERSION))
                                .font_size(11.5)
                                .fg(color(C_SUBTEXT)),
                        ),
                )
                .child(x_btn),
        )
        .child(Element::divider())
        .child(
            Element::label(
                "保留全部原有能力：自动登录与断线重连、WiFi 自动连接、关机/注销前退出登录、进程守护、开机自启、校园邮箱 DNS 修复、系统托盘。",
            )
            .font_size(12.5)
            .fg(color(C_SUBTEXT)),
        )
        .child(
            Element::label(
                "仅支持单实例运行（不能多开）：重复启动会唤起已有窗口；GUI 与 --headless 共用同一把互斥锁。",
            )
            .font_size(12.5)
            .fg(color(C_SUBTEXT)),
        )
        .child(
            Element::label(
                "界面由 windui 软件光栅自绘：单缓冲 + 固定窗口尺寸 + 不主动聚焦输入框，默认 150% 界面缩放（可调 100%–175%），各档位空闲私有内存均保持在 10 MB 以内。",
            )
            .font_size(12.5)
            .fg(color(C_SUBTEXT)),
        )
        .child(
            Element::label(
                "底部状态栏右侧实时显示进程私有内存（GetProcessMemoryInfo → PagefileUsage），每秒采样一次。",
            )
            .font_size(12.5)
            .fg(color(C_SUBTEXT)),
        )
        .child(
            Element::row()
                .width_match()
                .cross(Align::Center)
                .child(
                    Element::label("【−】最小化到任务栏 · 【×】隐藏到托盘（托盘右键退出）")
                        .font_size(11.0)
                        .fg(color(C_MUTED)),
                )
                .child(Element::flex_spacer())
                .child(close_btn),
        );

    Element::dialog(ui.about_open.clone(), panel)
}

fn build_main(ui: &Ui) -> Element {
    let body = Element::col()
        .width_match()
        .weight(1.0)
        .padding_edges(Insets::new(14, 2, 14, 0))
        .spacing(12)
        .child(build_hero(ui))
        .child(build_account_card(ui))
        .child(build_monitor_card(ui))
        .child(build_log_card());

    let status = Element::row()
        .width_match()
        .padding_edges(Insets::new(14, 10, 14, 12))
        .child(
            Element::leaf()
                .widget(StatusBar::new(ui.clone()))
                .height(34)
                .weight(1.0),
        );

    Element::col()
        .fill()
        .bg(color(C_BG))
        .child(build_title_bar(ui))
        .child(body)
        .child(status)
}

// ------------------------------------------------------------------ //
//  托盘图标（32×32 抗锯齿圆形，直通 RGBA 非预乘）
// ------------------------------------------------------------------ //
fn tray_icon_rgba(hex: u32) -> Vec<u8> {
    const S: i32 = 32;
    let (cr, cg, cb) = (((hex >> 16) & 0xFF) as f32, ((hex >> 8) & 0xFF) as f32, (hex & 0xFF) as f32);
    let (r_in, r_out) = (12.5f64, 14.2f64);
    let center = (S as f64 - 1.0) / 2.0;
    let mut out = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            let dx = x as f64 - center;
            let dy = y as f64 - center;
            let d = (dx * dx + dy * dy).sqrt();
            let alpha = if d <= r_in {
                1.0
            } else if d < r_out {
                1.0 - (d - r_in) / (r_out - r_in)
            } else {
                0.0
            };
            let i = ((y * S + x) * 4) as usize;
            out[i] = cr as u8;
            out[i + 1] = cg as u8;
            out[i + 2] = cb as u8;
            out[i + 3] = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    out
}

fn make_tray_icons() -> [Vec<u8>; 5] {
    [
        tray_icon_rgba(C_GRAY),
        tray_icon_rgba(C_ONLINE),
        tray_icon_rgba(C_OFFLINE),
        tray_icon_rgba(C_BUSY),
        tray_icon_rgba(C_OTHER),
    ]
}

// ------------------------------------------------------------------ //
//  入口
// ------------------------------------------------------------------ //
pub fn run() -> ! {
    // 单实例：--screenshot 离屏渲染只做视觉验证，不占用实例锁；其余 GUI 启动先仲裁
    let is_screenshot = std::env::args().any(|a| a == "--screenshot");
    if !is_screenshot {
        if !crate::instance::acquire() {
            // 已有实例：若首实例是 GUI（windui 单实例监听已就绪），转发本次参数并唤起窗口
            if windui::claim_instance(crate::instance::APP_ID) == windui::InstanceRole::Handoff {
                std::process::exit(0);
            }
            // 否则多半是 --headless 后台服务在运行
            crate::instance::show_already_running();
            std::process::exit(0);
        }
        if windui::claim_instance(crate::instance::APP_ID) == windui::InstanceRole::Handoff {
            std::process::exit(0);
        }
    }

    let cfg = config::load();
    // 初始界面缩放（默认 150%）：建窗前写入覆盖值，窗口按此比例创建
    let init_scale = config::clamp_ui_scale(cfg.ui_scale);
    windui::platform::win32::set_ui_scale_override(Some(init_scale));
    let shared = Arc::new(Mutex::new(Shared {
        log_text: String::new(),
        log_rev: 0,
        status: Status::Offline,
        cfg: cfg.clone(),
        manual_offline: false,
        medium: crate::netinfo::Medium::Unknown,
    }));
    let _ = SHARED.set(shared.clone());
    push_log("程序已启动, 后台监控运行中");
    // 进程守护: 在窗口创建前孵化, 连启动期崩溃也被覆盖; --watched 实例不再孵化(防增殖)
    if crate::guard::is_watched() {
        push_log("🛡 由进程守护自动重启");
    } else if cfg.guard {
        crate::guard::spawn(false);
    }
    // DNS 修复状态留痕(只读日志, 不提权; 与勾选不符时提示重新保存)
    if let Some(s) = crate::dnsfix::status() {
        push_log(&s);
    } else if cfg.dns_fix {
        push_log("⚠ 已勾选DNS修复但 hosts 无条目, 点[保存设置]重新应用");
    }
    // 关机/注销/重启前先退出登录：windui 没有暴露主窗口 wndproc，
    // 用隐藏消息窗口接收系统广播（与 headless 模式同一套实现）
    crate::shutdown::watch(|| {
        fire_shutdown_logout();
    });

    let domain_idx = DOMAINS.iter().position(|d| *d == cfg.domain).unwrap_or(0);
    let auto_start = crate::autostart::enabled();
    let ui = Ui(Rc::new(UiInner {
        f_user: signal(cfg.username.clone()),
        f_pwd: signal(cfg.password.clone()),
        f_server: signal(cfg.server.clone()),
        f_interval: signal(cfg.check_interval.to_string()),
        f_wifi: signal(cfg.wifi_ssid.clone()),
        f_domain: signal(domain_idx),
        f_auto: signal(auto_start),
        f_guard: signal(cfg.guard),
        f_dns: signal(cfg.dns_fix),
        about_open: signal(false),
        status_text: signal(String::new()),
        status_sub: signal(String::new()),
        status: Cell::new(Status::Offline),
        medium: Cell::new(crate::netinfo::Medium::Unknown),
        manual: Cell::new(false),
        log_seen_rev: Cell::new(shared.lock().unwrap().log_rev),
        mem_mb: Cell::new(0.0),
        scale: Cell::new(init_scale),
        zoom_text: signal(format!("{:.0}%", init_scale * 100.0)),
    }));
    sync_status_signals(&ui);

    let icons = make_tray_icons();
    let tray = Tray::new()
        .tooltip("校园网登录 · 检测中")
        .icon_rgba(32, 32, &icons[0])
        .on_left_click(|ctx| ctx.show_window())
        .on_double_click(|ctx| ctx.show_window())
        .menu(vec![
            TrayMenuItem::item("显示窗口", |ctx| ctx.show_window()),
            TrayMenuItem::item("隐藏到托盘", |ctx| ctx.hide_window()),
            TrayMenuItem::separator(),
            TrayMenuItem::item("退出", |ctx| ctx.quit()),
        ]);

    let minimized = std::env::args().any(|a| a == "--minimized");
    let mut app = App::new("校园网自动登录", 560, 748)
        .icon(
            WindowIcon::from_image(&Image::from_png_bytes(include_bytes!("../app-icon-256.png")).unwrap())
                .unwrap(),
        )
        .theme(app_theme())
        .frameless()
        .resizable(false)
        .min_size(560, 748)
        .bg(color(C_BG))
        .escape_closes_window(false)
        .screenshot_from_args()
        // 【−】走系统标准最小化（任务栏可见、可点击还原）；【×】隐藏到托盘而不是退出（真正退出走托盘菜单）
        .hide_on_close()
        .tray(tray)
        .single_instance(crate::instance::APP_ID, |_argv| {
            push_log("检测到重复启动，已唤起当前窗口");
        });
    if minimized {
        app = app.start_hidden();
    }
    let tray_handle = app.tray_handle();

    // 全局快捷键：Ctrl+= / Ctrl+- 逐档缩放界面，Ctrl+0 恢复默认 150%；Esc 关闭「关于」对话框（不关闭窗口）
    let ui_key = ui.clone();
    app = app.on_shortcut(move |_ctx, ev| {
        if ev.pressed && ev.ctrl {
            match ev.key {
                Key::Other(0xBB) | Key::NumpadAdd => {
                    let _ = step_zoom(&ui_key, 1);
                    return true;
                }
                Key::Other(0xBD) | Key::NumpadSubtract => {
                    let _ = step_zoom(&ui_key, -1);
                    return true;
                }
                Key::Other(0x30) | Key::Char('0') => {
                    apply_zoom(&ui_key, config::DEFAULT_UI_SCALE);
                    return true;
                }
                _ => {}
            }
        }
        if ev.pressed && ev.key == Key::Escape && ui_key.about_open.get() {
            ui_key.about_open.set(false);
            return true;
        }
        false
    });

    // 500ms 轮询后台状态 / 日志版本；每 1s 更新内存读数
    let ui_tick = ui.clone();
    let tray_tick = tray_handle.clone();
    let icons_tick = icons;
    let mut tick: u64 = 0;
    let mut last_dom_idx: usize = domain_idx;
    app = app.on_interval(Duration::from_millis(500), move |ctx| {
        tick += 1;
        let mut dirty = false;
        // 线路下拉框变化 → 立即落盘并联动切换物理网络(不用再点[保存设置])
        let dom_idx = ui_tick.f_domain.get().min(DOMAINS.len() - 1);
        if dom_idx != last_dom_idx {
            last_dom_idx = dom_idx;
            let d = DOMAINS[dom_idx];
            let mut changed = false;
            let snapshot = SHARED.get().and_then(|s| {
                s.lock().ok().map(|mut g| {
                    if g.cfg.domain != d {
                        g.cfg.domain = d.to_string();
                        changed = true;
                    }
                    g.cfg.clone()
                })
            });
            if changed {
                if let Some(cfg) = snapshot {
                    let _ = config::save(&cfg);
                }
                push_log(&format!("线路已切换: {}", d));
            }
            if let Some(target) = crate::media::target_for_domain(d) {
                spawn_medium_switch(target, d, true);
            }
            dirty = true;
        }
        let snap = SHARED
            .get()
            .and_then(|s| s.lock().ok().map(|g| (g.status, g.medium, g.manual_offline, g.log_rev)));
        if let Some((st, med, man, lrev)) = snap {
            let status_changed = tick == 1
                || st != ui_tick.status.get()
                || med != ui_tick.medium.get()
                || man != ui_tick.manual.get();
            if status_changed {
                ui_tick.status.set(st);
                ui_tick.medium.set(med);
                ui_tick.manual.set(man);
                sync_status_signals(&ui_tick);
                let idx = status_icon_idx(st);
                tray_tick.set_icon_rgba(32, 32, &icons_tick[idx]);
                tray_tick.set_tooltip(format!("校园网登录 · {}", tray_status_text(&ui_tick)));
                dirty = true;
            }
            if lrev != ui_tick.log_seen_rev.get() {
                ui_tick.log_seen_rev.set(lrev);
                dirty = true;
            }
        }
        if tick % 2 == 0 {
            let mb = private_mb();
            if (mb * 10.0).round() != (ui_tick.mem_mb.get() * 10.0).round() {
                ui_tick.mem_mb.set(mb);
                dirty = true;
            }
        }
        if dirty {
            ctx.mark_dirty_all();
        }
    });

    let main = build_main(&ui);
    let about = build_about_dialog(&ui);
    let root = Element::stack()
        .fill()
        .bg(color(C_BG))
        .child(main)
        .child(about);

    app = app.content(root);

    // 启动监控线程
    let (tx, rx) = mpsc::channel::<Cmd>();
    let _ = CMD_TX.set(tx);
    {
        let sh = shared.clone();
        std::thread::spawn(move || worker_loop(sh, rx));
    }
    // 启动时按已保存线路同步物理网络(@yd=无线 / @ydyx=有线); 已是目标介质则零动作
    if let Some(target) = crate::media::target_for_domain(&cfg.domain) {
        spawn_medium_switch(target, &cfg.domain, false);
    }

    app.run();
    // 托盘「退出」：窗口销毁后结束进程（后台监控线程随之退出）；【×】只是隐藏到托盘，不会走到这里
    std::process::exit(0);
}