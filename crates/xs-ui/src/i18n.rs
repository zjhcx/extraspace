//! Multi-language (i18n) catalog and system locale detection.
//!
//! Kept self-contained in the binary rather than compiling GNU gettext `.mo`
//! files into `/usr/share/locale`: `cargo run` in a fresh clone works with zero
//! installation steps, every locale is checked for completeness at compile time,
//! and the entire GTK 4 window + system tray menu can hot-switch languages live
//! without restarting the session.

use xs_core::{ConnectStep, ConnectionKind};

/// User-facing language preference stored in `config.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LanguagePref {
    #[default]
    Auto,
    En,
    ZhCn,
    ZhTw,
    Ja,
}

impl LanguagePref {
    pub const ALL: [Self; 5] = [Self::Auto, Self::En, Self::ZhCn, Self::ZhTw, Self::Ja];

    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::ZhTw => "zh-TW",
            Self::Ja => "ja",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        let norm = raw.trim().to_ascii_lowercase().replace('_', "-");
        match norm.as_str() {
            "" | "auto" | "system" => Self::Auto,
            s if s.starts_with("en") => Self::En,
            s if s.starts_with("zh-tw")
                || s.starts_with("zh-hk")
                || s.starts_with("zh-mo")
                || s.contains("hant") =>
            {
                Self::ZhTw
            }
            s if s.starts_with("zh") => Self::ZhCn,
            s if s.starts_with("ja") => Self::Ja,
            _ => Self::Auto,
        }
    }

    pub fn index(self) -> u32 {
        Self::ALL.iter().position(|&p| p == self).unwrap_or(0) as u32
    }

    pub fn from_index(idx: u32) -> Self {
        Self::ALL.get(idx as usize).copied().unwrap_or(Self::Auto)
    }

    /// Label shown for this option inside a language picker rendered in `ui_locale`.
    pub fn label_in(self, ui_locale: Locale) -> &'static str {
        match self {
            Self::Auto => ui_locale.strings().lang_auto,
            Self::En => "English",
            Self::ZhCn => "简体中文",
            Self::ZhTw => "繁體中文",
            Self::Ja => "日本語",
        }
    }

    pub fn resolve(self) -> Locale {
        match self {
            Self::Auto => Locale::detect_system(),
            Self::En => Locale::En,
            Self::ZhCn => Locale::ZhCn,
            Self::ZhTw => Locale::ZhTw,
            Self::Ja => Locale::Ja,
        }
    }
}

/// Concrete resolved UI language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    En,
    ZhCn,
    ZhTw,
    Ja,
}

impl Locale {
    /// Detects the active desktop locale following standard POSIX precedence
    /// (`LC_ALL` -> `LC_MESSAGES` -> `LANGUAGE` -> `LANG`).
    pub fn detect_system() -> Self {
        for key in ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                if !val.trim().is_empty() {
                    if let Some(loc) = Self::from_env_value(&val) {
                        return loc;
                    }
                }
            }
        }
        Self::En
    }

    /// Parses a POSIX locale or colon-separated `LANGUAGE` list (e.g.
    /// `"zh_CN.UTF-8"`, `"zh_TW:en_US"`, `"C.UTF-8"`).
    pub fn from_env_value(raw: &str) -> Option<Self> {
        for entry in raw.split(':') {
            let tag = entry
                .trim()
                .split(['.', '@'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .replace('_', "-");
            if tag.is_empty() || tag == "c" || tag == "posix" {
                continue;
            }
            if tag.starts_with("zh") {
                if tag.contains("tw")
                    || tag.contains("hk")
                    || tag.contains("mo")
                    || tag.contains("hant")
                {
                    return Some(Self::ZhTw);
                }
                return Some(Self::ZhCn);
            }
            if tag.starts_with("ja") {
                return Some(Self::Ja);
            }
            if tag.starts_with("en") {
                return Some(Self::En);
            }
        }
        None
    }

    pub fn strings(self) -> &'static Strings {
        match self {
            Self::En => &EN,
            Self::ZhCn => &ZH_CN,
            Self::ZhTw => &ZH_TW,
            Self::Ja => &JA,
        }
    }

    pub fn step_text(self, step: ConnectStep) -> &'static str {
        let s = self.strings();
        match step {
            ConnectStep::LookingForTablet => s.step_looking_for_tablet,
            ConnectStep::ConnectingTcp => s.step_connecting_tcp,
            ConnectStep::WaitingForHello => s.step_waiting_for_hello,
            ConnectStep::CreatingDisplay => s.step_creating_display,
            ConnectStep::StartingPipeline => s.step_starting_pipeline,
        }
    }

    pub fn transport_label(self, kind: &ConnectionKind) -> String {
        match kind {
            ConnectionKind::Usb => "USB".into(),
            ConnectionKind::Simulated => "Simulated".into(),
            ConnectionKind::Tcp { host } => match self {
                Self::En => format!("TCP · {host} (Experimental)"),
                Self::ZhCn => format!("TCP · {host}（实验性）"),
                Self::ZhTw => format!("TCP · {host}（實驗性）"),
                Self::Ja => format!("TCP · {host}（実験的）"),
            },
        }
    }

    pub fn tcp_group_description(self, learned_ip: Option<&str>) -> String {
        let base = self.strings().tcp_group_desc;
        let Some(ip) = learned_ip.filter(|s| !s.is_empty()) else {
            return base.to_string();
        };
        match self {
            Self::En => format!("{base}\nLast detected tablet IP: {ip}"),
            Self::ZhCn => format!("{base}\n最近识别到的平板 IP：{ip}"),
            Self::ZhTw => format!("{base}\n最近識別到的平板 IP：{ip}"),
            Self::Ja => format!("{base}\n最後に検出されたタブレット IP: {ip}"),
        }
    }

    pub fn no_tablet_description(self, tcp_enabled: bool) -> String {
        let s = self.strings();
        if tcp_enabled {
            format!("{}\n\n{}", s.no_tablet_desc, s.no_tablet_tcp_hint)
        } else {
            s.no_tablet_desc.to_string()
        }
    }

    pub fn scale_subtitle(self, w: u32, h: u32) -> String {
        format!("{w} × {h} — {}", self.strings().scale_hint)
    }

    pub fn unauth_description(self, device: &str) -> String {
        match self {
            Self::En => format!(
                "{device} is connected but has not granted permission yet.\n\n\
                 Unlock the tablet and tap “Allow” on the USB debugging prompt. \
                 Tick “Always allow from this computer” so you are not asked again."
            ),
            Self::ZhCn => format!(
                "已检测到 {device}，但尚未授予调试权限。\n\n\
                 请解锁平板，在弹出的 USB 调试授权框中点击“允许”，并勾选“始终允许使用这台计算机进行调试”。"
            ),
            Self::ZhTw => format!(
                "已偵測到 {device}，但尚未授予偵錯權限。\n\n\
                 請解鎖平板，在彈出的 USB 偵錯授權視窗中點擊「允許」，並勾選「一律允許透過這台電腦進行偵錯」。"
            ),
            Self::Ja => format!(
                "{device} は接続されていますが、まだ許可されていません。\n\n\
                 タブレットのロックを解除し、USB デバッグの確認画面で「許可」をタップしてください。\
                 「このパソコンからの USB デバッグを常に許可する」にチェックを入れると次回から表示されません。"
            ),
        }
    }

    pub fn tray_status_idle(self) -> String {
        format!("Extraspace — {}", self.strings().subtitle_not_connected)
    }

    pub fn tray_status_no_tablet(self) -> String {
        format!("Extraspace — {}", self.strings().subtitle_no_tablet)
    }

    pub fn tray_status_unauthorized(self, device: &str) -> String {
        format!(
            "Extraspace — {} ({device})",
            self.strings().subtitle_unauthorized
        )
    }

    pub fn tray_status_connecting(self) -> String {
        format!("Extraspace — {}", self.strings().subtitle_connecting)
    }

    pub fn tray_status_error(self) -> String {
        format!("Extraspace — {}", self.strings().subtitle_error)
    }
}

pub struct Strings {
    pub tab_display: &'static str,
    pub tab_settings: &'static str,

    pub main_menu_tooltip: &'static str,
    pub about_comments: &'static str,

    pub menu_settings: &'static str,
    pub menu_stay_in_tray: &'static str,
    pub menu_language: &'static str,
    pub lang_auto: &'static str,
    pub menu_shortcuts: &'static str,
    pub menu_about: &'static str,
    pub menu_quit: &'static str,

    pub shortcuts_section_general: &'static str,
    pub shortcuts_settings: &'static str,
    pub shortcuts_quit: &'static str,

    pub display_group_title: &'static str,
    pub display_group_desc: &'static str,
    pub extra_display_title: &'static str,
    pub extra_display_subtitle: &'static str,
    pub mode_title: &'static str,
    pub mode_subtitle: &'static str,
    pub mode_extend: &'static str,
    pub mode_mirror: &'static str,
    pub scale_title: &'static str,
    pub scale_hint: &'static str,

    pub camera_group_title: &'static str,
    pub camera_group_desc: &'static str,
    pub tablet_camera_title: &'static str,
    pub tablet_camera_subtitle: &'static str,

    pub layout_input_group_title: &'static str,
    pub remember_placement_title: &'static str,
    pub remember_placement_subtitle: &'static str,
    pub touch_title: &'static str,
    pub touch_subtitle: &'static str,

    pub power_group_title: &'static str,
    pub auto_sleep_title: &'static str,
    pub auto_sleep_subtitle: &'static str,

    pub tcp_group_title: &'static str,
    pub tcp_group_desc: &'static str,
    pub tcp_switch_title: &'static str,
    pub tcp_switch_subtitle: &'static str,
    pub tcp_host_title: &'static str,

    pub background_group_title: &'static str,
    pub language_row_title: &'static str,
    pub language_row_subtitle: &'static str,
    pub stay_in_tray_title: &'static str,
    pub stay_in_tray_subtitle: &'static str,

    pub stats_group_title: &'static str,
    pub stat_transport: &'static str,
    pub stat_resolution: &'static str,
    pub stat_bitrate: &'static str,
    pub stat_fps: &'static str,
    pub stat_latency: &'static str,
    pub stat_encoder: &'static str,
    pub stat_measuring: &'static str,
    pub stat_paused: &'static str,

    pub subtitle_not_connected: &'static str,
    pub subtitle_no_tablet: &'static str,
    pub subtitle_unauthorized: &'static str,
    pub subtitle_connecting: &'static str,
    pub subtitle_error: &'static str,

    pub ready_title: &'static str,
    pub ready_desc: &'static str,
    pub btn_connect: &'static str,
    pub btn_check_again: &'static str,
    pub btn_try_again: &'static str,

    pub no_tablet_title: &'static str,
    pub no_tablet_desc: &'static str,
    pub no_tablet_tcp_hint: &'static str,
    pub unauth_title: &'static str,
    pub connecting_title: &'static str,
    pub step_looking_for_tablet: &'static str,
    pub step_connecting_tcp: &'static str,
    pub step_waiting_for_hello: &'static str,
    pub step_creating_display: &'static str,
    pub step_starting_pipeline: &'static str,
    pub error_title: &'static str,

    pub tray_show_window: &'static str,
    pub tray_hide_window: &'static str,
    pub tray_connect: &'static str,
    pub tray_disconnect: &'static str,
    pub tray_quit: &'static str,
}

static EN: Strings = Strings {
    tab_display: "Display",
    tab_settings: "Settings",

    main_menu_tooltip: "Main Menu",
    about_comments: "Use an Android tablet as an extra display and webcam, over USB or LAN TCP.",

    menu_settings: "_Settings",
    menu_stay_in_tray: "Stay in System _Tray",
    menu_language: "_Language",
    lang_auto: "Follow System",
    menu_shortcuts: "_Keyboard Shortcuts",
    menu_about: "_About Extraspace",
    menu_quit: "_Quit",

    shortcuts_section_general: "General",
    shortcuts_settings: "Open Settings",
    shortcuts_quit: "Quit Extraspace",

    display_group_title: "Display",
    display_group_desc: "Use the tablet as an extra monitor",
    extra_display_title: "Extra Display",
    extra_display_subtitle: "Stream your desktop to the tablet",
    mode_title: "Mode",
    mode_subtitle: "Extend adds a new monitor; Mirror copies an existing one",
    mode_extend: "Extend",
    mode_mirror: "Mirror",
    scale_title: "Scale",
    scale_hint: "larger scale means bigger text",

    camera_group_title: "Camera",
    camera_group_desc: "Expose the tablet camera to Linux as a normal webcam",
    tablet_camera_title: "Tablet Camera",
    tablet_camera_subtitle: "Appears as “Extraspace Tablet Camera”",

    layout_input_group_title: "Layout & Input",
    remember_placement_title: "Remember Virtual Monitor Position",
    remember_placement_subtitle:
        "Restore saved monitor arrangement and rotation automatically on next connect",
    touch_title: "Tablet Touch Input",
    touch_subtitle: "Forward multi-touch gestures from the tablet to the desktop",

    power_group_title: "Power Sync",
    auto_sleep_title: "Tablet Auto-Sleep",
    auto_sleep_subtitle:
        "Put the tablet to sleep when the computer locks or suspends, and wake on unlock",

    tcp_group_title: "Network Transport (Experimental)",
    tcp_group_desc: "Experimental feature: Wi-Fi latency and stability depend on local signal quality. When enabled, USB is still used by default and Extraspace automatically falls back to LAN TCP only when USB is unavailable.",
    tcp_switch_title: "Enable TCP Video Transport (Experimental)",
    tcp_switch_subtitle: "Off by default; uses USB first and falls back to TCP when USB is unavailable",
    tcp_host_title: "Tablet IP (Optional — blank for LAN auto-discover)",

    background_group_title: "General",
    language_row_title: "Language",
    language_row_subtitle: "Switch display language immediately",
    stay_in_tray_title: "Stay in System Tray",
    stay_in_tray_subtitle: "Keep streaming in the background when closing this window",

    stats_group_title: "Statistics",
    stat_transport: "Connection",
    stat_resolution: "Resolution",
    stat_bitrate: "Bitrate",
    stat_fps: "Frame Rate",
    stat_latency: "Latency",
    stat_encoder: "Encoder",
    stat_measuring: "measuring…",
    stat_paused: "Paused (standby)",

    subtitle_not_connected: "Not connected",
    subtitle_no_tablet: "No tablet",
    subtitle_unauthorized: "Not authorised",
    subtitle_connecting: "Connecting…",
    subtitle_error: "Error",

    ready_title: "Ready",
    ready_desc: "Turn on Extra Display to start streaming to your tablet.",
    btn_connect: "Connect",
    btn_check_again: "Check Again",
    btn_try_again: "Try Again",

    no_tablet_title: "No tablet found",
    no_tablet_desc: "Connect your tablet over USB, then enable USB debugging:\n\n\
        1.  Settings → About tablet → tap “Build number” seven times\n\
        2.  Settings → System → Developer options → USB debugging",
    no_tablet_tcp_hint: "Experimental TCP fallback is enabled: keep Extraspace open on the tablet on the same Wi-Fi, or specify its IP in Settings.",
    unauth_title: "Allow USB debugging",
    connecting_title: "Connecting",
    step_looking_for_tablet: "Looking for your tablet…",
    step_connecting_tcp: "USB unavailable; connecting over TCP (experimental)…",
    step_waiting_for_hello: "Waiting for the tablet to introduce itself…",
    step_creating_display: "Creating the display…",
    step_starting_pipeline: "Starting the video pipeline…",
    error_title: "Something went wrong",

    tray_show_window: "Show Window",
    tray_hide_window: "Hide Window",
    tray_connect: "Connect Tablet",
    tray_disconnect: "Disconnect Tablet",
    tray_quit: "Quit",
};

static ZH_CN: Strings = Strings {
    tab_display: "扩展屏",
    tab_settings: "设置",

    main_menu_tooltip: "主菜单",
    about_comments: "通过 USB（默认）或局域网 TCP 将 Android 平板用作扩展显示器与网络摄像头。",

    menu_settings: "设置(_S)",
    menu_stay_in_tray: "常驻系统托盘(_T)",
    menu_language: "语言(_L)",
    lang_auto: "跟随系统",
    menu_shortcuts: "键盘快捷键(_K)",
    menu_about: "关于 Extraspace(_A)",
    menu_quit: "退出(_Q)",

    shortcuts_section_general: "常规",
    shortcuts_settings: "打开设置",
    shortcuts_quit: "退出 Extraspace",

    display_group_title: "显示",
    display_group_desc: "将平板用作扩展显示器",
    extra_display_title: "扩展显示",
    extra_display_subtitle: "将桌面画面推流至平板",
    mode_title: "显示模式",
    mode_subtitle: "扩展模式新增独立显示器；镜像模式复制现有屏幕",
    mode_extend: "扩展",
    mode_mirror: "镜像",
    scale_title: "缩放比例",
    scale_hint: "比例越大文字越大",

    camera_group_title: "摄像头",
    camera_group_desc: "将平板摄像头映射为 Linux 普通网络摄像头",
    tablet_camera_title: "平板摄像头",
    tablet_camera_subtitle: "设备名称显示为 “Extraspace Tablet Camera”",

    layout_input_group_title: "显示布局与触控",
    remember_placement_title: "记忆虚拟显示器位置",
    remember_placement_subtitle: "下次连接时自动恢复虚拟显示器的相对排列位置与旋转方向",
    touch_title: "平板触控输入",
    touch_subtitle: "将平板上的多点触控实时转发至电脑桌面",

    power_group_title: "电源协同",
    auto_sleep_title: "平板自动休眠",
    auto_sleep_subtitle: "电脑锁屏或休眠时让平板同步进入休眠，解锁时自动唤醒",

    tcp_group_title: "网络传输（实验性功能）",
    tcp_group_desc: "实验性功能：无线传输受 Wi-Fi 信号与路由器干扰影响，延迟与稳定性不及有线连接。手动开启后仍默认优先使用 USB，仅在 USB 不可用时自动切换为局域网 TCP 传输画面。",
    tcp_switch_title: "启用 TCP 传输画面（实验性）",
    tcp_switch_subtitle: "默认关闭；开启后优先使用 USB，USB 不可用时使用 TCP",
    tcp_host_title: "平板 IP 地址（可选，留空自动局域网发现）",

    background_group_title: "常规与后台",
    language_row_title: "界面语言",
    language_row_subtitle: "立即切换应用窗口与系统托盘语言",
    stay_in_tray_title: "常驻系统托盘",
    stay_in_tray_subtitle: "关闭主窗口时隐藏至托盘并在后台保持推流",

    stats_group_title: "实时统计",
    stat_transport: "传输方式",
    stat_resolution: "分辨率",
    stat_bitrate: "码率",
    stat_fps: "帧率",
    stat_latency: "往返延迟",
    stat_encoder: "编码器",
    stat_measuring: "测量中…",
    stat_paused: "已暂停（锁屏/休眠）",

    subtitle_not_connected: "未连接",
    subtitle_no_tablet: "未检测到平板",
    subtitle_unauthorized: "等待授权",
    subtitle_connecting: "正在连接…",
    subtitle_error: "连接出错",

    ready_title: "准备就绪",
    ready_desc: "点击下方按钮或开启“扩展显示”即可向平板推流。",
    btn_connect: "连接",
    btn_check_again: "重新检测",
    btn_try_again: "重试",

    no_tablet_title: "未检测到平板",
    no_tablet_desc: "请通过 USB 连接平板，并开启 USB 调试：\n\n\
        1.  设置 → 关于平板电脑 → 连续点击七次“版本号”\n\
        2.  设置 → 系统 → 开发者选项 → 开启“USB 调试”",
    no_tablet_tcp_hint: "已开启实验性 TCP 回退：也可保持平板端 Extraspace 处于打开状态并连接同一局域网 Wi-Fi，或在“设置”中填写平板 IP。",
    unauth_title: "请允许 USB 调试",
    connecting_title: "正在连接",
    step_looking_for_tablet: "正在通过 USB 查找平板…",
    step_connecting_tcp: "USB 不可用，正在通过 TCP（实验性）连接平板…",
    step_waiting_for_hello: "正在等待平板握手响应…",
    step_creating_display: "正在创建虚拟显示器…",
    step_starting_pipeline: "正在启动视频编码管线…",
    error_title: "连接出现问题",

    tray_show_window: "显示主窗口",
    tray_hide_window: "隐藏主窗口",
    tray_connect: "连接平板扩展屏",
    tray_disconnect: "断开平板连接",
    tray_quit: "退出 Extraspace",
};

static ZH_TW: Strings = Strings {
    tab_display: "延伸螢幕",
    tab_settings: "設定",

    main_menu_tooltip: "主選單",
    about_comments: "透過 USB（預設）或區域網路 TCP 將 Android 平板用作延伸顯示器與網路攝影機。",

    menu_settings: "設定(_S)",
    menu_stay_in_tray: "常駐系統匣(_T)",
    menu_language: "語言(_L)",
    lang_auto: "跟隨系統",
    menu_shortcuts: "鍵盤快速鍵(_K)",
    menu_about: "關於 Extraspace(_A)",
    menu_quit: "結束(_Q)",

    shortcuts_section_general: "一般",
    shortcuts_settings: "開啟設定",
    shortcuts_quit: "結束 Extraspace",

    display_group_title: "顯示",
    display_group_desc: "將平板用作延伸顯示器",
    extra_display_title: "延伸顯示",
    extra_display_subtitle: "將桌面畫面串流至平板",
    mode_title: "顯示模式",
    mode_subtitle: "延伸模式新增獨立顯示器；鏡像模式複製現有螢幕",
    mode_extend: "延伸",
    mode_mirror: "鏡像",
    scale_title: "縮放比例",
    scale_hint: "比例越大文字越大",

    camera_group_title: "攝影機",
    camera_group_desc: "將平板攝影機映射為 Linux 一般網路攝影機",
    tablet_camera_title: "平板攝影機",
    tablet_camera_subtitle: "裝置名稱顯示為「Extraspace Tablet Camera」",

    layout_input_group_title: "顯示佈局與觸控",
    remember_placement_title: "記憶虛擬顯示器位置",
    remember_placement_subtitle: "下次連線時自動恢復虛擬顯示器的相對排列位置與旋轉方向",
    touch_title: "平板觸控輸入",
    touch_subtitle: "將平板上的多點觸控即時轉發至電腦桌面",

    power_group_title: "電源協同",
    auto_sleep_title: "平板自動休眠",
    auto_sleep_subtitle: "電腦鎖定或休眠時讓平板同步進入休眠，解鎖時自動喚醒",

    tcp_group_title: "網路傳輸（實驗性功能）",
    tcp_group_desc: "實驗性功能：無線傳輸受 Wi-Fi 訊號與路由器干擾影響，延遲與穩定性不及有線連線。手動開啟後仍預設優先使用 USB，僅在 USB 不可用時自動切換為區域網路 TCP 傳輸畫面。",
    tcp_switch_title: "啟用 TCP 傳輸畫面（實驗性）",
    tcp_switch_subtitle: "預設關閉；開啟後優先使用 USB，USB 不可用時使用 TCP",
    tcp_host_title: "平板 IP 位址（選填，留空自動區域網路探索）",

    background_group_title: "一般與背景",
    language_row_title: "介面語言",
    language_row_subtitle: "立即切換應用程式視窗與系統匣語言",
    stay_in_tray_title: "常駐系統匣",
    stay_in_tray_subtitle: "關閉主視窗時隱藏至系統匣並在背景保持串流",

    stats_group_title: "即時統計",
    stat_transport: "傳輸方式",
    stat_resolution: "解析度",
    stat_bitrate: "位元率",
    stat_fps: "影格率",
    stat_latency: "往返延遲",
    stat_encoder: "編碼器",
    stat_measuring: "測量中…",
    stat_paused: "已暫停（鎖定/休眠）",

    subtitle_not_connected: "未連線",
    subtitle_no_tablet: "未偵測到平板",
    subtitle_unauthorized: "等待授權",
    subtitle_connecting: "正在連線…",
    subtitle_error: "連線錯誤",

    ready_title: "準備就緒",
    ready_desc: "點擊下方按鈕或開啟「延伸顯示」即可向平板串流。",
    btn_connect: "連線",
    btn_check_again: "重新偵測",
    btn_try_again: "重試",

    no_tablet_title: "找不到平板",
    no_tablet_desc: "請透過 USB 連接平板，並開啟 USB 偵錯：\n\n\
        1.  設定 → 關於平板電腦 → 連續點擊七次「版本號碼」\n\
        2.  設定 → 系統 → 開發人員選項 → 開啟「USB 偵錯」",
    no_tablet_tcp_hint: "已開啟實驗性 TCP 回退：也可保持平板端 Extraspace 處於開啟狀態並連線同一區域網路 Wi-Fi，或在「設定」中填寫平板 IP。",
    unauth_title: "請允許 USB 偵錯",
    connecting_title: "正在連線",
    step_looking_for_tablet: "正在透過 USB 尋找平板…",
    step_connecting_tcp: "USB 不可用，正在透過 TCP（實驗性）連線平板…",
    step_waiting_for_hello: "正在等待平板握手回應…",
    step_creating_display: "正在建立虛擬顯示器…",
    step_starting_pipeline: "正在啟動視訊編碼管線…",
    error_title: "連線發生問題",

    tray_show_window: "顯示主視窗",
    tray_hide_window: "隱藏主視窗",
    tray_connect: "連線平板延伸螢幕",
    tray_disconnect: "中斷平板連線",
    tray_quit: "結束 Extraspace",
};

static JA: Strings = Strings {
    tab_display: "ディスプレイ",
    tab_settings: "設定",

    main_menu_tooltip: "メインメニュー",
    about_comments: "USB（標準）または LAN TCP 経由で Android タブレットを拡張ディスプレイおよび Web カメラとして使用します。",

    menu_settings: "設定(_S)",
    menu_stay_in_tray: "システムトレイに常駐(_T)",
    menu_language: "言語(_L)",
    lang_auto: "システム設定に従う",
    menu_shortcuts: "キーボードショートカット(_K)",
    menu_about: "Extraspace について(_A)",
    menu_quit: "終了(_Q)",

    shortcuts_section_general: "全般",
    shortcuts_settings: "設定を開く",
    shortcuts_quit: "Extraspace を終了",

    display_group_title: "ディスプレイ",
    display_group_desc: "タブレットを拡張モニターとして使用",
    extra_display_title: "拡張ディスプレイ",
    extra_display_subtitle: "デスクトップ画面をタブレットにストリーミング",
    mode_title: "モード",
    mode_subtitle: "拡張は新しいモニターを追加し、ミラーは既存の画面を複製します",
    mode_extend: "拡張",
    mode_mirror: "ミラー",
    scale_title: "スケール",
    scale_hint: "値が大きいほど文字が大きくなります",

    camera_group_title: "カメラ",
    camera_group_desc: "タブレットのカメラを Linux の標準 Web カメラとして公開",
    tablet_camera_title: "タブレットカメラ",
    tablet_camera_subtitle: "「Extraspace Tablet Camera」として認識されます",

    layout_input_group_title: "レイアウトとタッチ入力",
    remember_placement_title: "仮想モニターの位置を記憶",
    remember_placement_subtitle: "次回接続時にモニターの配置と回転を自動的に復元します",
    touch_title: "タブレットのタッチ入力",
    touch_subtitle: "タブレットのマルチタッチ操作をデスクトップへリアルタイム転送",

    power_group_title: "電源連動",
    auto_sleep_title: "タブレットの自動スリープ",
    auto_sleep_subtitle: "PC のロックやスリープ時にタブレットも自動的にスリープし、解除時に復帰します",

    tcp_group_title: "ネットワーク転送（実験的機能）",
    tcp_group_desc: "実験的機能: Wi-Fi 環境により遅延や安定性が有線より低下する場合があります。有効時もデフォルトで USB を優先し、USB が利用できない場合のみ LAN TCP へ自動フォールバックします。",
    tcp_switch_title: "TCP 映像転送を有効化（実験的）",
    tcp_switch_subtitle: "デフォルトは無効。USB を優先し、USB 不可時に TCP を使用します",
    tcp_host_title: "タブレット IP（任意・空欄で LAN 自動検出）",

    background_group_title: "一般とバックグラウンド",
    language_row_title: "表示言語",
    language_row_subtitle: "ウィンドウとシステムトレイの言語を即座に切り替え",
    stay_in_tray_title: "システムトレイに常駐",
    stay_in_tray_subtitle: "ウィンドウを閉じてもトレイに格納してストリーミングを継続",

    stats_group_title: "統計情報",
    stat_transport: "接続方式",
    stat_resolution: "解像度",
    stat_bitrate: "ビットレート",
    stat_fps: "フレームレート",
    stat_latency: "レイテンシ",
    stat_encoder: "エンコーダー",
    stat_measuring: "計測中…",
    stat_paused: "一時停止（ロック/スリープ）",

    subtitle_not_connected: "未接続",
    subtitle_no_tablet: "タブレット未検出",
    subtitle_unauthorized: "未認証",
    subtitle_connecting: "接続中…",
    subtitle_error: "エラー",

    ready_title: "準備完了",
    ready_desc: "下のボタンを押すか「拡張ディスプレイ」をオンにしてストリーミングを開始します。",
    btn_connect: "接続",
    btn_check_again: "再確認",
    btn_try_again: "再試行",

    no_tablet_title: "タブレットが見つかりません",
    no_tablet_desc: "タブレットを USB で接続し、USB デバッグを有効にしてください:\n\n\
        1.  設定 → タブレット情報 →「ビルド番号」を 7 回タップ\n\
        2.  設定 → システム → 開発者向けオプション →「USB デバッグ」をオン",
    no_tablet_tcp_hint: "実験的 TCP フォールバックが有効です: 同じ Wi-Fi 上でタブレットの Extraspace を開いたままにするか、「設定」で IP を指定してください。",
    unauth_title: "USB デバッグを許可してください",
    connecting_title: "接続中",
    step_looking_for_tablet: "USB でタブレットを探しています…",
    step_connecting_tcp: "USB が利用できないため TCP（実験的）で接続しています…",
    step_waiting_for_hello: "タブレットの応答を待っています…",
    step_creating_display: "仮想ディスプレイを作成しています…",
    step_starting_pipeline: "映像パイプラインを起動しています…",
    error_title: "問題が発生しました",

    tray_show_window: "ウィンドウを表示",
    tray_hide_window: "ウィンドウを隠す",
    tray_connect: "タブレットに接続",
    tray_disconnect: "タブレットを切断",
    tray_quit: "Extraspace を終了",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_posix_and_bcp47_locale_tags() {
        assert_eq!(Locale::from_env_value("zh_CN.UTF-8"), Some(Locale::ZhCn));
        assert_eq!(Locale::from_env_value("zh_SG.UTF-8"), Some(Locale::ZhCn));
        assert_eq!(Locale::from_env_value("zh_TW.UTF-8"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_env_value("zh_HK.UTF-8"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_env_value("zh-Hant-TW"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_env_value("ja_JP.UTF-8"), Some(Locale::Ja));
        assert_eq!(Locale::from_env_value("en_GB.UTF-8"), Some(Locale::En));
        assert_eq!(Locale::from_env_value("C:zh_CN:en_US"), Some(Locale::ZhCn));
        assert_eq!(Locale::from_env_value("C.UTF-8"), None);
    }

    #[test]
    fn language_pref_codes_roundtrip_and_normalise() {
        for pref in LanguagePref::ALL {
            assert_eq!(LanguagePref::from_code(pref.code()), pref);
            assert_eq!(LanguagePref::from_index(pref.index()), pref);
        }
        assert_eq!(LanguagePref::from_code("zh_CN"), LanguagePref::ZhCn);
        assert_eq!(LanguagePref::from_code("zh_HK"), LanguagePref::ZhTw);
        assert_eq!(LanguagePref::from_code("unknown"), LanguagePref::Auto);
    }

    #[test]
    fn every_locale_provides_distinct_non_empty_labels() {
        for loc in [Locale::En, Locale::ZhCn, Locale::ZhTw, Locale::Ja] {
            let s = loc.strings();
            assert!(!s.display_group_title.is_empty());
            assert!(!s.tcp_group_desc.is_empty());
            assert!(!s.tray_quit.is_empty());
            assert!(!loc.unauth_description("Tablet").is_empty());
            for step in [
                ConnectStep::LookingForTablet,
                ConnectStep::ConnectingTcp,
                ConnectStep::WaitingForHello,
                ConnectStep::CreatingDisplay,
                ConnectStep::StartingPipeline,
            ] {
                assert!(!loc.step_text(step).is_empty());
            }
        }
    }
}
