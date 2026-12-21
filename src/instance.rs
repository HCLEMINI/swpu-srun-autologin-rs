//! 单实例控制：GUI 与 `--headless` 共用同一个命名互斥锁，保证同一登录会话只运行一个常驻实例。
//!
//! - [`acquire`]：抢全局命名互斥锁；失败表示已有实例在运行。
//! - GUI 侧再配合 windui 的 `claim_instance` / `App::single_instance`：重复启动 GUI 时
//!   把本次命令行转发给首实例，并由 windui 自动唤起已有窗口。
//! - `--screenshot`（离屏验证）、CLI 子命令、`--watchdog`、`--dnsfix-*` 等辅助进程不参与仲裁。

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;

/// windui 单实例 app_id：同时派生 WM_COPYDATA 监听窗口类名与 windui 自己的命名 Mutex。
pub const APP_ID: &str = "HCLEMINI.SrunAutoLogin";

/// GUI 与 headless 共用的全局命名互斥锁（`Local\` = 当前登录会话内唯一）。
const GLOBAL_MUTEX: &str = "Local\\HCLEMINI.SrunAutoLogin.Resident";

/// 尝试成为当前会话唯一的常驻实例。
/// 返回 `true` = 已持锁（首实例）；`false` = 已有实例在运行。
/// 成功时句柄故意不关闭，跟随进程退出由系统释放。
pub fn acquire() -> bool {
    let name: Vec<u16> = GLOBAL_MUTEX
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        SetLastError(0);
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() {
            // 创建失败保守按首实例处理，不阻塞启动
            return true;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            false
        } else {
            true
        }
    }
}

/// 已有实例（通常是 `--headless` 后台服务）在运行且无法唤起窗口时，弹出提示。
pub fn show_already_running() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
    let text: Vec<u16> = "程序已在运行（单实例模式），不能重复启动。\n\n\
        如果是 --headless 后台服务在运行，请先退出该进程；\n\
        否则请通过任务栏或系统托盘切换到已有窗口。"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let caption: Vec<u16> = "校园网自动登录"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}