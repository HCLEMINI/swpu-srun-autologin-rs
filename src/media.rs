//! 物理网络切换 —— 让界面「线路」选择真正决定走有线还是无线。
//! 映射: 移动无线(@yd) → WiFi; 移动有线(@ydyx) → 以太网。
//! 做法: 无线目标先确保 WiFi 已连接(连不上不动有线, 防断网), 再禁用有线网卡;
//!       有线目标启用有线网卡(无线保持连接作备用, Windows 按跃点自动优先有线)。
//! 权限: 禁用/启用网卡需要管理员 —— 与 dnsfix 同套路, 父进程 runas 提权重入自身
//!       执行 `--media-set <wired|wireless>`, 子进程只做网卡开关后立即退出。
//! 当前出口判定: UDP connect 一个公网地址(不发包)取本地源 IP, 再按网卡类型归类,
//!       跟随系统路由表的真实选择。

use std::net::UdpSocket;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW, SEE_MASK_NOCLOSEPROCESS};

use crate::netinfo::Medium;

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW(与 autostart.rs 同款)

/// 线路后缀 → 物理网络; 非「移动无线/移动有线」两条线路返回 None(不动物理网络)
pub fn target_for_domain(domain: &str) -> Option<Medium> {
    match domain {
        "@yd" => Some(Medium::Wireless),
        "@ydyx" => Some(Medium::Wired),
        _ => None,
    }
}

/// 当前系统默认路由实际走哪种介质(按发出流量的源 IP 归属网卡判定)
pub fn active_medium() -> Medium {
    let Ok(s) = UdpSocket::bind("0.0.0.0:0") else {
        return Medium::Unknown;
    };
    if s.connect("223.5.5.5:80").is_err() {
        return Medium::Unknown;
    }
    match s.local_addr() {
        Ok(a) => crate::netinfo::medium_of_ip(&a.ip().to_string()),
        Err(_) => Medium::Unknown,
    }
}

/// 切换物理网络到指定介质。Ok(true)=完成切换, Ok(false)=本来就在该介质(零提权)。
pub fn switch(target: Medium) -> Result<bool, String> {
    if active_medium() == target {
        return Ok(false);
    }
    match target {
        Medium::Wireless => {
            // 先确保 WiFi 已关联(无 WiFi 可用则直接失败, 绝不动有线避免断网)
            let cfg = crate::config::load();
            let ssid = if cfg.wifi_ssid.trim().is_empty() {
                crate::wifi::current_ssid()?
                    .ok_or_else(|| "未连接 WiFi, 且配置里 WiFi 名称为空".to_string())?
            } else {
                cfg.wifi_ssid.trim().to_string()
            };
            // ensure 返回 Ok(false) 只表示刚发起 WlanConnect, 不代表已经关联/DHCP 成功;
            // 先等到目标 SSID 真正关联且 WLAN 拿到可用 IPv4+默认网关, 再禁用有线, 失败不动有线
            crate::wifi::ensure(&ssid)?;
            wait_wireless_ready(&ssid, 20)?;
            elevated_run("--media-set wireless")?;
            wait_medium(Medium::Wireless, 12)
        }
        Medium::Wired => {
            elevated_run("--media-set wired")?;
            wait_medium(Medium::Wired, 25) // 首次启用网卡后 DHCP 拿地址可能较慢, 给足 25s
        }
        Medium::Unknown => Err("未知的目标网络类型".into()),
    }
}

/// 等 WiFi 真正就绪(已关联目标 SSID + 无线网卡已拿到非 APIPA IPv4 与默认网关)。
/// 还没禁用有线时调用: 超时直接报错返回, 保证「WiFi 没连上就不动有线」。
fn wait_wireless_ready(ssid: &str, secs: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let associated = matches!(
            crate::wifi::current_ssid(),
            Ok(Some(cur)) if cur.eq_ignore_ascii_case(ssid)
        );
        if associated && crate::netinfo::medium_ready(Medium::Wireless) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "WiFi「{}」未就绪(未关联或未拿到地址)，已保持有线不变",
                ssid
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn wait_medium(target: Medium, secs: u64) -> Result<bool, String> {
    for _ in 0..(secs * 2) {
        if active_medium() == target {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "等待{}就绪超时(请检查网线 / WiFi 信号)",
        match target {
            Medium::Wired => "有线",
            Medium::Wireless => "无线",
            Medium::Unknown => "",
        }
    ))
}

/// 提权重入自身执行网卡开关(runas; 本机策略可能静默同意, 普通环境弹一次 UAC)
fn elevated_run(args: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("取自身路径失败: {}", e))?;
    let exe_w: Vec<u16> = exe.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let verb_w: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let args_w: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS;
        sei.lpVerb = verb_w.as_ptr();
        sei.lpFile = exe_w.as_ptr();
        sei.lpParameters = args_w.as_ptr();
        sei.nShow = 0; // SW_HIDE
        if ShellExecuteExW(&mut sei) == 0 {
            return Err("提权失败或已被取消".to_string());
        }
        if sei.hProcess.is_null() {
            return Err("未取得子进程句柄".to_string());
        }
        WaitForSingleObject(sei.hProcess, 30_000);
        let mut code: u32 = 1;
        GetExitCodeProcess(sei.hProcess, &mut code);
        CloseHandle(sei.hProcess);
        if code != 0 {
            return Err(format!("切换子进程失败 (exit=0x{:X})", code));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ //
//  提权子进程入口(main.rs --media-set 调用): 只开关有线网卡, 立刻退出
// ------------------------------------------------------------------ //

pub fn child(target: &str) -> i32 {
    let t = match target.trim() {
        "wired" => Medium::Wired,
        "wireless" => Medium::Wireless,
        _ => {
            crate::logger::append_line("网络切换: 非法参数(仅支持 wired/wireless)");
            return 2;
        }
    };
    match apply_child(t) {
        Ok(msg) => {
            crate::logger::append_line(&format!("网络切换: {}", msg));
            0
        }
        Err(e) => {
            crate::logger::append_line(&format!("网络切换失败: {}", e));
            1
        }
    }
}

fn apply_child(t: Medium) -> Result<String, String> {
    let eths = wired_adapters()?;
    if eths.is_empty() {
        return Err("未找到有线网卡(物理以太网适配器)".into());
    }
    let enable = t == Medium::Wired;
    for name in &eths {
        set_adapter_enabled(name, enable)?;
    }
    Ok(format!(
        "有线网卡( {} ) 已{}",
        eths.join(" / "),
        if enable { "启用" } else { "禁用" }
    ))
}

/// PowerShell 单引号字符串转义
fn psq(s: &str) -> String {
    s.replace('\'', "''")
}

/// 运行一段 PowerShell 脚本(隐藏窗口), 返回 stdout
/// 用 -EncodedCommand(UTF-16LE + Base64) 传脚本: 避免中文网卡名(如“以太网”)在命令行编码里变成 ?????
fn run_ps(script: &str) -> Result<String, String> {
    let full = format!(
        "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; {}",
        script
    );
    let bytes: Vec<u8> = full.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let enc = base64(&bytes);
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &enc,
        ])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("PowerShell 启动失败: {}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(format!(
            "PowerShell 执行失败: {}",
            if stderr.is_empty() { stdout } else { stderr }
        ));
    }
    Ok(stdout)
}

/// 最小 Base64 编码(标准字母表, 带 = 填充), 免得为这一处引依赖
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        s.push(T[(n >> 18 & 63) as usize] as char);
        s.push(T[(n >> 12 & 63) as usize] as char);
        s.push(if c.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        s.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    s
}

/// 枚举物理有线网卡(排除 WiFi / 蓝牙 / 虚拟网卡: Sangfor VNIC、Hyper-V 等)
fn wired_adapters() -> Result<Vec<String>, String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
Get-NetAdapter -Physical | Where-Object {
    $_.InterfaceDescription -notmatch '(?i)wi-?fi|wireless|802\.11|bluetooth'
} | ForEach-Object { $_.Name }
"#;
    let out = run_ps(script)?;
    Ok(out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// 按需启用/禁用指定网卡(幂等: 已是目标状态则零动作)
fn set_adapter_enabled(name: &str, enable: bool) -> Result<(), String> {
    let n = psq(name);
    let want = if enable { "Up" } else { "Down" };
    let cmd = if enable { "Enable-NetAdapter" } else { "Disable-NetAdapter" };
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ $a = Get-NetAdapter -Name '{n}' -ErrorAction Stop; if ($a.AdminStatus -ne '{want}') {{ {cmd} -Name '{n}' -Confirm:$false -ErrorAction Stop }}; exit 0 }} catch {{ Write-Output $_.Exception.Message; exit 1 }}"
    );
    match run_ps(&script) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{} 网卡{}失败: {}", if enable { "启用" } else { "禁用" }, name, e)),
    }
}