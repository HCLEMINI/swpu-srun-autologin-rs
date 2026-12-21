//! 配置读写 —— 与 Python 版共用同一个 config.json(字段完全兼容)

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "d_server")]
    pub server: String,
    #[serde(default = "d_ac_id")]
    pub ac_id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "d_domain")]
    pub domain: String,
    #[serde(default = "d_interval")]
    pub check_interval: u64,
    /// 断网时自动连接的 WiFi SSID(空 = 禁用自动连 WiFi)
    #[serde(default = "d_wifi_ssid")]
    pub wifi_ssid: String,
    /// 进程守护: 异常退出(非手动关闭/非关机)自动重启
    #[serde(default = "d_guard")]
    pub guard: bool,
    /// 校园邮箱 DNS 修复: 把 mail.swpu.edu.cn 公网 IP 固定进 hosts(校园 DNS 会返回路由不到的内网 IP)
    #[serde(default)]
    pub dns_fix: bool,
    /// 界面缩放比例（1.0–1.75，默认 1.5 = 150%）
    #[serde(default = "d_ui_scale")]
    pub ui_scale: f32,
}

fn d_server() -> String {
    "172.16.245.50".into()
}
fn d_ac_id() -> String {
    "1".into()
}
fn d_domain() -> String {
    "@yd".into()
}
fn d_interval() -> u64 {
    20
}
fn d_wifi_ssid() -> String {
    "SWPU-EDU".into()
}
fn d_guard() -> bool {
    true
}
fn d_ui_scale() -> f32 {
    1.5
}

/// 默认界面缩放比例（150%）
pub const DEFAULT_UI_SCALE: f32 = 1.5;
pub const MIN_UI_SCALE: f32 = 1.0;
/// 最高档 175%：帧缓冲随缩放比例平方增长，200% 会使空闲私有内存略超 10 MB，故封顶 175%
pub const MAX_UI_SCALE: f32 = 1.75;

/// 把任意输入夹到合法缩放范围；非有限值回落到默认 150%
pub fn clamp_ui_scale(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(MIN_UI_SCALE, MAX_UI_SCALE)
    } else {
        DEFAULT_UI_SCALE
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: d_server(),
            ac_id: d_ac_id(),
            username: String::new(),
            password: String::new(),
            domain: d_domain(),
            check_interval: d_interval(),
            wifi_ssid: d_wifi_ssid(),
            guard: d_guard(),
            dns_fix: false,
            ui_scale: d_ui_scale(),
        }
    }
}

/// 配置文件位置: EXE 同目录(打包/开发一致)
pub fn config_path() -> PathBuf {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    dir.join("config.json")
}

pub fn load() -> Config {
    let p = config_path();
    if let Ok(s) = std::fs::read_to_string(&p) {
        if let Ok(mut c) = serde_json::from_str::<Config>(&s) {
            c.ui_scale = clamp_ui_scale(c.ui_scale);
            return c;
        }
        eprintln!("[config] 解析失败, 使用默认配置: {}", p.display());
    }
    Config::default()
}

pub fn save(cfg: &Config) -> Result<(), String> {
    let s = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(config_path(), s).map_err(|e| e.to_string())
}
