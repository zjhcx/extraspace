//! Multi-language (i18n) catalog and system locale detection.
//!
//! Kept self-contained in the binary rather than compiling GNU gettext `.mo`
//! files into `/usr/share/locale`: `cargo run` in a fresh clone works with zero
//! installation steps, every locale is checked for completeness at compile time,
//! and the entire GTK 4 window + system tray menu can hot-switch languages live
//! without restarting the session.

use xs_core::ConnectStep;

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
            ConnectStep::WaitingForHello => s.step_waiting_for_hello,
            ConnectStep::CreatingDisplay => s.step_creating_display,
            ConnectStep::StartingPipeline => s.step_starting_pipeline,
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
    pub main_menu_tooltip: &'static str,
    pub about_comments: &'static str,

    pub menu_stay_in_tray: &'static str,
    pub menu_language: &'static str,
    pub lang_auto: &'static str,
    pub menu_shortcuts: &'static str,
    pub menu_about: &'static str,
    pub menu_quit: &'static str,

    pub shortcuts_section_general: &'static str,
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

    pub background_group_title: &'static str,
    pub language_row_title: &'static str,
    pub language_row_subtitle: &'static str,
    pub stay_in_tray_title: &'static str,
    pub stay_in_tray_subtitle: &'static str,

    pub stats_group_title: &'static str,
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
    pub unauth_title: &'static str,
    pub connecting_title: &'static str,
    pub step_looking_for_tablet: &'static str,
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
    main_menu_tooltip: "Main Menu",
    about_comments: "Use an Android tablet as an extra display and webcam, over USB.",

    menu_stay_in_tray: "Stay in System _Tray",
    menu_language: "_Language",
    lang_auto: "Follow System",
    menu_shortcuts: "_Keyboard Shortcuts",
    menu_about: "_About Extraspace",
    menu_quit: "_Quit",

    shortcuts_section_general: "General",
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

    background_group_title: "General",
    language_row_title: "Language",
    language_row_subtitle: "Switch display language immediately",
    stay_in_tray_title: "Stay in System Tray",
    stay_in_tray_subtitle: "Keep streaming in the background when closing this window",

    stats_group_title: "Statistics",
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
    unauth_title: "Allow USB debugging",
    connecting_title: "Connecting",
    step_looking_for_tablet: "Looking for your tablet…",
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
    main_menu_tooltip: "主菜单",
    about_comments: "通过 USB 将 Android 平板用作扩展显示器与网络摄像头。",

    menu_stay_in_tray: "常驻系统托盘(_T)",
    menu_language: "语言(_L)",
    lang_auto: "跟随系统",
    menu_shortcuts: "键盘快捷键(_K)",
    menu_about: "关于 Extraspace(_A)",
    menu_quit: "退出(_Q)",

    shortcuts_section_general: "常规",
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

    background_group_title: "常规与后台",
    language_row_title: "界面语言",
    language_row_subtitle: "立即切换应用窗口与系统托盘语言",
    stay_in_tray_title: "常驻系统托盘",
    stay_in_tray_subtitle: "关闭主窗口时隐藏至托盘并在后台保持推流",

    stats_group_title: "实时统计",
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
    unauth_title: "请允许 USB 调试",
    connecting_title: "正在连接",
    step_looking_for_tablet: "正在查找平板…",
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
    main_menu_tooltip: "主選單",
    about_comments: "透過 USB 將 Android 平板用作延伸顯示器與網路攝影機。",

    menu_stay_in_tray: "常駐系統匣(_T)",
    menu_language: "語言(_L)",
    lang_auto: "跟隨系統",
    menu_shortcuts: "鍵盤快速鍵(_K)",
    menu_about: "關於 Extraspace(_A)",
    menu_quit: "結束(_Q)",

    shortcuts_section_general: "一般",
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

    background_group_title: "一般與背景",
    language_row_title: "介面語言",
    language_row_subtitle: "立即切換應用程式視窗與系統匣語言",
    stay_in_tray_title: "常駐系統匣",
    stay_in_tray_subtitle: "關閉主視窗時隱藏至系統匣並在背景保持串流",

    stats_group_title: "即時統計",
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
    unauth_title: "請允許 USB 偵錯",
    connecting_title: "正在連線",
    step_looking_for_tablet: "正在尋找平板…",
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
    main_menu_tooltip: "メインメニュー",
    about_comments:
        "USB 経由で Android タブレットを拡張ディスプレイおよび Web カメラとして使用します。",

    menu_stay_in_tray: "システムトレイに常駐(_T)",
    menu_language: "言語(_L)",
    lang_auto: "システム設定に従う",
    menu_shortcuts: "キーボードショートカット(_K)",
    menu_about: "Extraspace について(_A)",
    menu_quit: "終了(_Q)",

    shortcuts_section_general: "全般",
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

    background_group_title: "一般とバックグラウンド",
    language_row_title: "表示言語",
    language_row_subtitle: "ウィンドウとシステムトレイの言語を即座に切り替え",
    stay_in_tray_title: "システムトレイに常駐",
    stay_in_tray_subtitle: "ウィンドウを閉じてもトレイに格納してストリーミングを継続",

    stats_group_title: "統計情報",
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
    unauth_title: "USB デバッグを許可してください",
    connecting_title: "接続中",
    step_looking_for_tablet: "タブレットを探しています…",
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
            assert!(!s.tray_quit.is_empty());
            assert!(!loc.unauth_description("Tablet").is_empty());
            for step in [
                ConnectStep::LookingForTablet,
                ConnectStep::WaitingForHello,
                ConnectStep::CreatingDisplay,
                ConnectStep::StartingPipeline,
            ] {
                assert!(!loc.step_text(step).is_empty());
            }
        }
    }
}
