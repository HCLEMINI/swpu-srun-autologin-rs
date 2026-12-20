# SWPU 校园网自动登录（Rust + windui 版）

> ⚡ 针对 **西南石油大学** 校园网的自动登录客户端，Rust 原生实现，界面基于 **windui 0.40.0** 软件光栅自绘。
> 解决学校更新网络后，官方客户端在**有线连接上"秒连秒断"**的问题。

> 🔗 **与旧版的关系**：本仓库是原 Python 版（[swpu-srun-autologin](https://github.com/HCLEMINI/swpu-srun-autologin)）的 Rust 重构版；
> 本版把原先的裸 Win32/GDI 界面整体重构为 windui 0.40.0 界面，功能与 `config.json` 完全兼容。

![主界面](docs/screenshots/windui-main.png)

<details>
<summary>关于对话框截图</summary>

![关于对话框](docs/screenshots/windui-about.png)

</details>

---

## 特点

| 特性 | 说明 |
|------|------|
| 🎨 windui 界面 | Rust + [windui](https://crates.io/crates/windui) 0.40.0 无边框自绘界面、圆角卡片、状态卡、自绘日志视图（软换行 / 滚轮回看 / 拖动滚动条）、关于对话框、应用图标 |
| 🪶 低内存 + 内存显示 | 底部状态栏右侧实时显示**私有提交内存**（`GetProcessMemoryInfo → PagefileUsage`，1 秒采样）；空闲实测约 **6.7 MB**（见下文），目标 <10 MB |
| 🔁 自动登录/重连 | 后台周期探活，断连自动重连（失败退避，不刷屏） |
| 📶 WiFi 自连 | 断网时自动连接 `SWPU-EDU`（可在配置中修改），系统未自动连 WiFi 也能登录 |
| 🔌 关机注销 | 检测到系统关机/注销/重启时先向校园网退出登录，避免直接断电触发 reject、下次开机被拒连 WiFi |
| 📌 系统托盘 | 状态圆点图标随状态变色（绿=已连接 / 红=未连接 / 橙=连接中 / 蓝=其他网络）、悬停提示同步；左键唤起窗口；最小化缩回托盘；关闭按钮真正退出；`--minimized` 静默启动 |
| ⏯ 开机自启 | 注册表 Run 键「登录时」启动（界面复选框 / `--install` / `--uninstall`，免提权免弹窗） |
| 🔒 加密验证 | XXTEA + Srun 自定义 base64 + HMAC-MD5 + SHA1，与官方前端**逐字节交叉验证** |
| 🧠 四态探测 | 门户 rad_user_info 权威认证态 × NCSI 联合判定（已认证/未认证/其他网络/无网），实时显示会话走有线还是无线；其他网络已联网时跳过登录；`login_error` 自动注销清场重试；手动「断开」后暂停自动重连 |
| 📝 落盘日志 | 运行日志写入 EXE 同目录 `srun_service.log`，关机注销结果事后可查；界面内日志支持软换行与滚轮回看历史 |
| 🛡 进程守护 | 崩溃、panic、被强杀等**异常退出后 3 秒自动重启**（手动退出/关机不重启）；默认开启，界面可取消 |
| 📮 邮箱 DNS 修复 | 可选项：校园 DNS 对 `mail.swpu.edu.cn` 返回路由不到的内网 IP 时，自动查公网 IP 提权固定进 hosts 并验证；**每 6 小时自检**，学校换 IP 自动跟进更新；取消勾选恢复默认 |

## 内存占用说明

界面重构为 windui 软件光栅后，做了这些针对性优化（都在 `vendor/windui` 与 `src/gui.rs` 里）：

- **单缓冲补丁**：windui 的 Win32 软件后端去掉一份整窗后备缓冲（与 QDirLite / CodeDock 同款补丁）。
- **UI 缩放封顶 125%**：高 DPI 屏幕（如 2560×1600 @175%）下把物理像素帧缓冲压到约一半，界面仍然清晰。
- **固定窗口尺寸**：不提供最大化，帧缓冲大小恒定（560×748 逻辑像素）。
- **不主动聚焦输入框**：启动时不加载中文输入法 TSF（约省 6 MB）；首次点击输入框时系统会加载输入法，私有内存会临时上涨几 MB，这是系统输入法占用。
- **自绘日志视图**：按可见行裁剪绘制，只缓存最近约 6 万字符日志；内存读数仅在字面变化时触发重绘。

本机实测（Windows 11，2560×1600 @175%，UI 缩放封顶 125%，空闲状态）：

| 指标 | 数值 |
|------|------|
| 进程私有提交内存（PagefileUsage，等同状态栏「内存」显示） | **6.67 MB** |
| 工作集（含共享 DLL，任务管理器「内存」列） | 25.3 MB |
| 空闲 CPU（4 秒采样） | 16 ms（约 0.4% 单核） |
| EXE 体积 | ~2.0 MB（单文件，无运行时依赖） |

> 不同系统主题/DPI/字体环境下读数会有 ±1 MB 波动，以状态栏右侧实时读数为准。

## 快速开始

```bash
# 1) 构建(需要 Rust 工具链; 或直接用 release/srun.exe)
cargo build --release          # 或用 build.bat

# 2) 配置: 复制 config.example.json 为 config.json, 填入学号密码
#    wifi_ssid: 断网时自动连接的 WiFi 名(留空 = 不自动连 WiFi, 纯有线场景可关闭)
#    (release\ 目录下运行同理)

# 3) 运行
srun.exe                # GUI(托盘)
srun.exe --minimized    # 静默启动进托盘
srun.exe --headless     # 无界面服务(后台常驻连网)
```

命令行：`--check` 查网络状态（校园网已认证/未认证/其他网络/无网）/ `--login` 登录 / `--logout` 注销 / `--selftest` 加密自检 / `--wifi [SSID]` 查询当前 WiFi 或尝试连接指定 WiFi。

> 🛡 进程守护默认开启：异常退出会自动重启，因此强杀单个 srun.exe 会"复活"（属预期）。彻底停止请用托盘「退出」或先取消勾选进程守护；更新 exe 时托盘退出后等 1~2 秒（看门狗随之退出）再复制。连续 5 次启动即崩会自动放弃守护，防止死循环。

> 📶 自动连 WiFi 需系统已保存过目标网络的配置文件（手动连接过一次即可），程序用 Windows 原生 Native Wifi API 连接，无需管理员权限。

## 线路对照（GUI「线路」下拉）

| 下拉显示 | 后缀 | 说明 |
|------|------|------|
| 移动无线 · @yd | `@yd` | 校园 WiFi |
| 移动有线 · @ydyx | `@ydyx` | **插网线的真正有线网络** |
| 电信 · @dxwx | `@dxwx` | 电信线路 |
| 学生 · @stu | `@stu` | 学生线路 |
| 教师 · @tch | `@tch` | 教师线路 |

## 目录结构

```
├── src/            # main/crypto/http/srun/config/gui/windui 界面 + wifi/shutdown/autostart/logger/guard/dnsfix
├── vendor/windui/  # windui 0.40.0（含单缓冲 + UI 缩放封顶补丁）
├── docs/           # 排查记录 + 界面截图
├── release/        # 成品 srun.exe(运行时需同目录 config.json)
├── app.ico / app-icon-*.png / app.manifest / app.rc / app.res / build.rs
├── build.bat       # 一键构建
├── config.example.json
├── LICENSE / README.md
```

## 排查记录

- [宿舍有线 + 路由器「登录成功但没网」（2026-12）](docs/宿舍有线路由器排查记录.md)：路由器 WAN 用 PPPoE 拨号会被学校的域准入系统 `172.16.245.33` 拦截，**改成 DHCP 即可**。含两条线路对照测试过程、`172.16.245.33` 与 `logon.exe` 的分析、小米路由器本地 API。

## 免责声明

仅供西南石油大学在校学生个人学习与日常联网使用；程序仅执行与浏览器等价的认证请求，**不绕过计费**。使用者自负责任。

## License

[MIT](LICENSE)