//! 校园邮箱 DNS 修复 —— 可选项, 修复 mail.swpu.edu.cn 解析故障(2026-11-28 实证两次)。
//! 根因: 校园 DNS 对该域名返回本机路由不到的内网 A 记录(192.168.1.7), 换网卡 DNS 会
//! 影响 Srun 认证等校内解析, 故只把学校公网 IP 固定进 hosts(系统级域名映射表)。
//! 流程: 公共 DNS 查公网 IP → ShellExecuteExW runas 提权重入自身写入 hosts → 刷缓存 → 验证。
//! 学校换公网 IP 后再次保存即自动更新(复发处理手册的自动化)。
//! ⚠ hosts 含 GBK 中文注释, 全程按字节手术, 禁止 String lossy 往返(会写坏中文)。

use std::io::Write;
use std::net::ToSocketAddrs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW, SEE_MASK_NOCLOSEPROCESS};

const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW(与 autostart.rs 同款)

pub const HOST: &str = "mail.swpu.edu.cn";
/// 查公网 IP 用的公共 DNS(避开校园 DNS 的污染答案)
const PUBLIC_DNS: &str = "223.5.5.5";
/// 本程序管理的块标记(ASCII, 便于字节匹配)
const MARK_BEGIN: &[u8] = b"# >>> srun dnsfix mail.swpu.edu.cn";
const MARK_END: &[u8] = b"# <<< srun dnsfix";
/// 2026-11-28 手工修复留下的旧块标记(自动收编, 避免同域双条目)
const LEGACY_BEGIN: &[u8] = b"# >>> mail.swpu.edu.cn fix";
const LEGACY_END: &[u8] = b"# <<< mail.swpu.edu.cn fix";

fn hosts_path() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    PathBuf::from(root).join(r"System32\drivers\etc\hosts")
}

fn read_hosts_bytes() -> Result<Vec<u8>, String> {
    std::fs::read(hosts_path()).map_err(|e| format!("读取 hosts 失败: {}", e))
}

/// 行(去 \r 与首尾空白)是否以标记开头
fn line_starts(line: &[u8], mark: &[u8]) -> bool {
    let t: Vec<u8> = line
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect();
    t.starts_with(mark)
}

/// 从字节行列表中删除 [BEGIN..END] 包围的块(含围栏行), 返回是否删过
fn remove_block(lines: &mut Vec<Vec<u8>>, begin: &[u8], end: &[u8]) -> bool {
    if let Some(i) = lines.iter().position(|l| line_starts(l, begin)) {
        if let Some(jrel) = lines[i..].iter().position(|l| line_starts(l, end)) {
            let j = i + jrel;
            lines.drain(i..=j);
            return true;
        }
    }
    false
}

/// 扫描 hosts 全文: 命中 "IP mail.swpu.edu.cn" 形态的行 → 返回该 IP
/// (覆盖本程序块与手工修复条目, 未启用/不存在返回 None)
pub fn pinned_ip() -> Option<String> {
    let data = read_hosts_bytes().ok()?;
    for raw in data.split(|b| *b == b'\n') {
        let line: Vec<u8> = raw.iter().copied().skip_while(|b| b.is_ascii_whitespace()).collect();
        if line.starts_with(b"#") {
            continue;
        }
        let mut it = line.splitn(2, |b| b.is_ascii_whitespace());
        let tok1 = it.next().unwrap_or(&[]);
        let tok2 = it.next().unwrap_or(&[]);
        let t2: Vec<u8> = tok2.iter().copied().skip_while(|b| b.is_ascii_whitespace()).collect();
        if t2.starts_with(HOST.as_bytes()) && parse_ipv4(tok1).is_some() {
            return Some(String::from_utf8_lossy(tok1).into_owned());
        }
    }
    None
}

pub fn has_block() -> bool {
    pinned_ip().is_some()
}

/// 解析严格 IPv4(四段 0-255)
fn parse_ipv4(s: &[u8]) -> Option<std::net::Ipv4Addr> {
    std::str::from_utf8(s).ok()?.parse().ok()
}

/// 去掉行尾 \r(字节切片无 trim_end_matches, 手写)
fn strip_cr(mut l: Vec<u8>) -> Vec<u8> {
    while l.last() == Some(&b'\r') {
        l.pop();
    }
    l
}

/// 私网/保留段过滤(公网候选必须不在其中)
fn is_private_v4(ip: &str) -> bool {
    let mut it = ip.split('.');
    let (a, b) = (it.next().and_then(|x| x.parse::<u32>().ok()), it.next().and_then(|x| x.parse::<u32>().ok()));
    match (a, b) {
        (Some(10), _) | (Some(127), _) | (Some(192), Some(168)) | (Some(169), Some(254)) => true,
        (Some(172), Some(b)) => (16..=31).contains(&b),
        (Some(100), Some(b)) => (64..=127).contains(&b),
        _ => false,
    }
}

/// 从任意编码(GBK/UTF-8)的 nslookup 输出中提取全部 IPv4 字面量
fn extract_ipv4s(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for cand in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        if cand.matches('.').count() == 3 {
            if let Ok(_ip) = cand.parse::<std::net::Ipv4Addr>() {
                out.push(cand.to_string());
            }
        }
    }
    out
}

/// 经公共 DNS 查询学校公网 IP。优先 210.41.*(学校自有段, 记录验证过),
/// 过滤掉 DNS 服务器自身地址与私网/保留段
pub fn query_public_ip() -> Result<String, String> {
    let out = Command::new("nslookup")
        .arg(HOST)
        .arg(PUBLIC_DNS)
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("nslookup 启动失败: {}", e))?;
    if !out.status.success() {
        return Err(format!("nslookup 失败 (exit={:?})", out.status.code()));
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut cands: Vec<String> = extract_ipv4s(&text)
        .into_iter()
        .filter(|ip| ip != PUBLIC_DNS && !is_private_v4(ip))
        .collect();
    cands.sort_by_key(|ip| !ip.starts_with("210.41.")); // 学校段优先
    cands.dedup();
    cands.first().cloned().ok_or_else(|| "公共 DNS 未能解析出公网 IPv4".to_string())
}

/// 提权重入自身执行 hosts 写入(runas; UAC 拒绝/取消则报错)。
/// 教训(autostart.rs): 宽字符串必须先存变量, 不能临时 Vec as_ptr
fn elevated_run(args: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("取自身路径失败: {}", e))?;
    let exe_w: Vec<u16> = exe.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let verb_w: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let args_w: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS; // 拿 hProcess 等子进程结束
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
            return Err(format!("修复子进程失败 (exit=0x{:X})", code));
        }
    }
    Ok(())
}

/// 外部验证: 系统解析该域名(读 hosts)且结果 == 固定 IP
fn verify(ip: &str) -> bool {
    match (HOST, 443u16).to_socket_addrs() {
        Ok(addrs) => addrs
            .map(|a| a.ip().to_string())
            .find(|s| s == ip)
            .is_some(),
        Err(_) => false,
    }
}

// ------------------------------------------------------------------ //
//  提权子进程入口(main.rs --dnsfix-install / --dnsfix-remove 调用)
// ------------------------------------------------------------------ //

fn flush_dns() -> bool {
    Command::new("ipconfig")
        .arg("/flushdns")
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 写入(或更新)管理块; 顺带收编手工修复旧块。幂等。
pub fn install_child(ip: &str) -> i32 {
    let r = (|| -> Result<(), String> {
        let data = read_hosts_bytes()?;
        // 首次操作前备份原文件(只备份一次, 保留最初状态)
        let bak = hosts_path().with_extension("bak-srun");
        if !bak.exists() {
            std::fs::copy(hosts_path(), &bak).map_err(|e| format!("备份失败: {}", e))?;
        }
        let mut lines: Vec<Vec<u8>> = data
            .split(|b| *b == b'\n')
            .map(|l| strip_cr(l.to_vec()))
            .collect();
        let mut legacy = remove_block(&mut lines, LEGACY_BEGIN, LEGACY_END);
        legacy |= remove_block(&mut lines, MARK_BEGIN, MARK_END);
        while lines.last().map(|l| l.iter().all(|b| b.is_ascii_whitespace())).unwrap_or(false) {
            lines.pop();
        }
        lines.push(Vec::new()); // 空行分隔
        lines.push(format!("{} (managed by srun.exe; campus DNS may return unreachable intranet IP; public IP verified)", String::from_utf8_lossy(MARK_BEGIN)).into_bytes());
        lines.push(format!("{} {}", ip, HOST).into_bytes());
        lines.push(MARK_END.to_vec());
        let mut buf = lines.join(&b'\n');
        buf.push(b'\n');
        std::fs::write(hosts_path(), &buf).map_err(|e| format!("写入 hosts 失败: {}", e))?;
        if !flush_dns() {
            return Err("hosts 已写但刷新 DNS 缓存失败".into());
        }
        if legacy {
            crate::logger::append_line("DNS修复: 已收编手工修复条目(统一由程序管理)");
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            crate::logger::append_line(&format!("DNS修复: hosts 已固定 {} → {} , 缓存已刷新", HOST, ip));
            0
        }
        Err(e) => {
            crate::logger::append_line(&format!("DNS修复写入失败: {}", e));
            1
        }
    }
}

/// 移除管理块与手工旧块, 恢复系统默认解析
pub fn remove_child() -> i32 {
    let r = (|| -> Result<bool, String> {
        let data = read_hosts_bytes()?;
        let mut lines: Vec<Vec<u8>> = data
            .split(|b| *b == b'\n')
            .map(|l| strip_cr(l.to_vec()))
            .collect();
        let mut removed = remove_block(&mut lines, MARK_BEGIN, MARK_END);
        removed |= remove_block(&mut lines, LEGACY_BEGIN, LEGACY_END);
        if !removed {
            return Ok(false);
        }
        while lines.last().map(|l| l.iter().all(|b| b.is_ascii_whitespace())).unwrap_or(false) {
            lines.pop();
        }
        let mut buf = lines.join(&b'\n');
        buf.push(b'\n');
        std::fs::write(hosts_path(), &buf).map_err(|e| format!("写入 hosts 失败: {}", e))?;
        if !flush_dns() {
            return Err("hosts 已清但刷新 DNS 缓存失败".into());
        }
        Ok(true)
    })();
    match r {
        Ok(true) => {
            crate::logger::append_line("DNS修复: hosts 条目已移除, 恢复系统默认解析");
            0
        }
        Ok(false) => 0,
        Err(e) => {
            crate::logger::append_line(&format!("DNS修复移除失败: {}", e));
            1
        }
    }
}

// ------------------------------------------------------------------ //
//  父进程入口(GUI 保存设置调用; 无变化时零提权)
// ------------------------------------------------------------------ //

/// 启用/更新: 查公网 IP → 已一致则跳过, 否则提权写入 → 验证解析。
/// 返回生效的 IP
pub fn apply() -> Result<String, String> {
    let ip = query_public_ip()?;
    if pinned_ip().as_deref() == Some(ip.as_str()) {
        return Ok(ip); // 已是最新, 免提权免打扰
    }
    elevated_run(&format!("--dnsfix-install {}", ip))?;
    if verify(&ip) {
        Ok(ip)
    } else {
        Err("hosts 已写入但系统解析未生效(防火墙/策略拦截?)".into())
    }
}

/// 停用: 提权移除(无条目则零提权直接成功)
pub fn remove() -> Result<(), String> {
    if !has_block() {
        return Ok(());
    }
    elevated_run("--dnsfix-remove")?;
    if has_block() {
        Err("移除后 hosts 中仍有条目".into())
    } else {
        Ok(())
    }
}

/// 提权入口前的参数防线: 只接受合法公网 IPv4 才允许写 hosts
pub fn parse_and_check(ip: &str) -> bool {
    if ip.parse::<std::net::Ipv4Addr>().is_err() {
        return false;
    }
    !is_private_v4(ip)
}

/// 周期自检(GUI/headless 每 6h 调一次): 固定 IP 的 443 仍可达则零动作;
/// 失效 → 查公共 DNS 新 IP → 变了就提权更新(学校换 IP 的自动化)。
/// 返回 Some(日志) 表示发生了动作或异常, None = 健康无操作
pub fn periodic_check() -> Option<String> {
    // 条目缺失(被人清了 hosts) → 直接重应用
    let pinned = match pinned_ip() {
        Some(ip) => ip,
        None => {
            return match apply() {
                Ok(ip) => Some(format!("✓ DNS修复条目丢失, 已重新固定: {HOST} → {ip}")),
                Err(e) => Some(format!("⚠ DNS修复重应用失败: {}", e)),
            }
        }
    };
    // 443 可达性探测(3s 超时); 可达 = 健康, 什么都不做
    let addr = format!("{}:443", pinned);
    if let Ok(sa) = addr.parse::<std::net::SocketAddr>() {
        if std::net::TcpStream::connect_timeout(&sa, std::time::Duration::from_secs(3)).is_ok() {
            return None;
        }
    }
    // 不可达 → 查公共 DNS(失败=无外网, 静默跳过下次再试)
    let new = query_public_ip().ok()?;
    if new == pinned {
        return Some(format!(
            "⚠ DNS修复: 固定 IP {} 的 443 不可达, 但公共 DNS 仍返回它(可能学校服务故障), 暂不改动",
            pinned
        ));
    }
    match apply() {
        Ok(ip) => Some(format!(
            "🔄 学校公网 IP 已变更: {} → {}, hosts 已更新并验证",
            pinned, ip
        )),
        Err(e) => Some(format!("⚠ DNS修复更新失败: {} (仍固定 {})", e, pinned)),
    }
}

/// 状态行(GUI 启动日志用); 未启用返回 None
pub fn status() -> Option<String> {
    pinned_ip().map(|ip| format!("DNS修复: {} 已固定 → {} (勾选可由程序托管)", HOST, ip))
}
