//! 宿主窗口与应用状态：监听剪贴板、处理热键、托盘菜单、粘贴和宏。
//!
//! 一切都跑在主线程的消息循环里；SQLite 写入交给 store 的后台线程。
//! 状态放在 thread_local 的 RefCell 中，弹出模态循环（菜单、消息框）前必须先释放借用。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::clip::{self, ClipData, Formats, ReadOptions};
use crate::config::{Config, Macro, Step};
use crate::history::{Entry, History};
use crate::keys::Combo;
use crate::panel::{self, Row};
use crate::store::{Record, Store};
use crate::tray::{self, MenuCmd, MenuState};
use crate::{autostart, input, log};

pub const HOST_CLASS: PCWSTR = w!("clipstack_host");
/// 第二个实例启动时发给已运行实例：打开历史面板。
pub const WM_SHOW_PANEL: u32 = WM_APP + 20;

const TIMER_RESTORE: usize = 1;
const TIMER_TRAY: usize = 2;
const HK_PASTE_PREVIOUS: i32 = 1;
const HK_SHOW_PANEL: i32 = 2;
const HK_TOGGLE_PAUSE: i32 = 3;
const HK_MACRO_BASE: i32 = 100;
const TRIGGER_TIMEOUT: Duration = Duration::from_millis(400);
const MODIFIER_TIMEOUT: Duration = Duration::from_millis(1500);
const TRAY_CLASSES: [&str; 3] = ["Shell_TrayWnd", "NotifyIconOverflowWindow", "TopLevelWindowForOverflowXamlIsland"];

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug)]
enum Action {
    PastePrevious,
    ShowPanel,
    TogglePause,
    Macro(usize),
}

pub struct Init {
    pub cfg: Config,
    pub cfg_path: PathBuf,
    pub data_dir: PathBuf,
    pub store: Store,
    pub entries: Vec<Entry>,
    pub first_run: bool,
    pub startup_errors: Vec<String>,
}

struct App {
    hwnd: HWND,
    icon: HICON,
    cfg: Config,
    macros: Vec<Macro>,
    cfg_path: PathBuf,
    data_dir: PathBuf,
    store: Store,
    history: History,
    formats: Formats,
    paused: bool,
    /// 我们自己最后一次写剪贴板后的序列号，对应的更新通知要忽略。
    own_seq: u32,
    last_seq: u32,
    /// 面板上一次搜索的内容，用来合并连续的输入事件。
    last_query: String,
    /// 当前剪贴板内容是否就是 history[0]（被忽略的内容不算），决定粘贴后要不要恢复。
    current_recorded: bool,
    prev_foreground: HWND,
    hotkeys: HashMap<i32, Action>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn row(key: i64, preview: String) -> Row {
    Row { key, label: if preview.is_empty() { "（空白）".into() } else { preview } }
}

fn beep() {
    let _ = unsafe { MessageBeep(MB_OK) };
}

pub fn message_box(text: &str) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("clipstack"), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
    }
}

fn confirm(text: &str) -> bool {
    let res = unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("clipstack"), MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND)
    };
    res == IDYES
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

/// 判断窗口是否适合作为粘贴目标：排除无效句柄、本进程窗口（面板 / 宿主）及系统托盘任务栏。
fn is_paste_target(hwnd: HWND, own_pid: u32) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let pid = window_pid(hwnd);
    if pid == 0 || pid == own_pid {
        return false;
    }
    let cls = class_name(hwnd);
    !TRAY_CLASSES.iter().any(|&s| cls.eq_ignore_ascii_case(s))
}

/// 当前前台是否已落到目标窗口（或其同一进程激活的弹窗）。
fn same_target(fg: HWND, target: HWND) -> bool {
    if fg.is_invalid() || target.is_invalid() {
        return false;
    }
    if fg == target {
        return true;
    }
    let (fg_pid, target_pid) = (window_pid(fg), window_pid(target));
    fg_pid != 0 && fg_pid == target_pid
}

/// 等目标线程处理完激活消息并恢复内部控件焦点，再留一点时间给 Electron / Swing 等异步渲染层。
fn wait_focus_ready(hwnd: HWND) {
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if tid != 0 {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(120) {
            let mut gti = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            if unsafe { GetGUIThreadInfo(tid, &mut gti) }.is_ok() && !gti.hwndFocus.is_invalid() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    thread::sleep(Duration::from_millis(50));
}

/// 切回目标窗口，等它真正拿到前台再发按键。
/// 调用时面板尚未隐藏，当前进程仍持有前台切换权限；目标激活后面板会随失焦隐藏。
fn focus_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        panel::hide();
        return false;
    }
    unsafe {
        let _ = ReleaseCapture();
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = panel::force_foreground(hwnd);
    }
    panel::hide();
    let start = Instant::now();
    while !same_target(unsafe { GetForegroundWindow() }, hwnd) && start.elapsed() < Duration::from_millis(300) {
        thread::sleep(Duration::from_millis(10));
        let _ = panel::force_foreground(hwnd);
    }
    if !same_target(unsafe { GetForegroundWindow() }, hwnd) {
        return false;
    }
    wait_focus_ready(hwnd);
    true
}

pub fn run(init: Init) {
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let hinst: HINSTANCE = hinst.into();
        let icon = tray::create_icon(GetSystemMetrics(SM_CXSMICON));
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_proc),
            hInstance: hinst,
            hIcon: icon,
            lpszClassName: HOST_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW,
            HOST_CLASS,
            w!("clipstack"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                message_box(&format!("创建窗口失败：{e}"));
                return;
            }
        };
        let tb_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.store(tb_msg, Ordering::Relaxed);
        if tb_msg != 0 {
            // 高权限运行时允许接收普通权限 Explorer 广播的 TaskbarCreated
            let _ = ChangeWindowMessageFilterEx(hwnd, tb_msg, MSGFLT_ALLOW, None);
        }
        if let Err(e) = panel::create(hwnd, icon) {
            log::write(format!("panel create failed: {e}"));
        }
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            message_box(&format!("无法监听剪贴板：{e}"));
        }

        let macros = init.cfg.compile_macros().unwrap_or_default();
        let max_items = init.cfg.general.max_items;
        let mut app = App {
            hwnd,
            icon,
            cfg: init.cfg,
            macros,
            cfg_path: init.cfg_path,
            data_dir: init.data_dir,
            store: init.store,
            history: History::new(init.entries, max_items),
            formats: Formats::register(),
            paused: false,
            own_seq: 0,
            last_seq: 0,
            last_query: String::new(),
            current_recorded: false,
            prev_foreground: HWND::default(),
            hotkeys: HashMap::new(),
        };
        app.ensure_tray();
        let mut errors = init.startup_errors;
        errors.extend(app.register_hotkeys());
        // 把启动时剪贴板里已有的内容记为“当前”
        app.on_clipboard_update();
        let panel_hotkey = app.cfg.hotkeys.show_panel.clone();
        let paste_hotkey = app.cfg.hotkeys.paste_previous.clone();
        APP.with(|a| *a.borrow_mut() = Some(app));

        if init.first_run {
            tray::notify(
                hwnd,
                "clipstack 已在后台运行",
                &format!("{panel_hotkey} 打开剪贴板历史，{paste_hotkey} 粘贴上一条。右键托盘图标可修改设置。"),
            );
        }
        if !errors.is_empty() {
            message_box(&errors.join("\n"));
        }
    };

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // 释放 App：Store 的 Drop 会等后台线程把剩余写入做完
    drop(APP.with(|a| a.borrow_mut().take()));
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            with_app(|a| a.on_clipboard_update());
        }
        WM_HOTKEY => {
            with_app(|a| a.on_hotkey(wp.0 as i32));
        }
        WM_TIMER if wp.0 == TIMER_RESTORE => {
            with_app(|a| a.restore_current());
        }
        WM_TIMER if wp.0 == TIMER_TRAY => {
            with_app(|a| a.ensure_tray());
        }
        tray::WM_TRAY => match (lp.0 & 0xFFFF) as u32 {
            WM_LBUTTONUP => {
                with_app(|a| a.show_panel());
            }
            WM_RBUTTONUP => tray_menu(hwnd),
            _ => {}
        },
        panel::WM_PANEL_PASTE => {
            with_app(|a| a.paste_key(wp.0 as i64, lp.0 != 0));
        }
        panel::WM_PANEL_QUERY => {
            with_app(|a| a.on_panel_query());
        }
        panel::WM_PANEL_DELETE => {
            with_app(|a| a.delete_key(wp.0 as i64));
        }
        WM_SHOW_PANEL => {
            with_app(|a| a.show_panel());
        }
        WM_ENDSESSION if wp.0 != 0 => {
            // 注销 / 关机：立即落盘
            with_app(|a| a.cleanup());
            drop(APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.take())));
        }
        WM_DESTROY => {
            with_app(|a| a.cleanup());
            unsafe { PostQuitMessage(0) };
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            // 资源管理器重启后托盘图标会丢，需要重新添加
            with_app(|a| {
                if !tray::add(a.hwnd, a.icon, &a.tip()) {
                    a.schedule_tray_retry();
                }
            });
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn tray_menu(hwnd: HWND) {
    let Some(state) = with_app(|a| a.menu_state()) else {
        return;
    };
    let Some(cmd) = tray::show_menu(hwnd, &state) else {
        return;
    };
    match cmd {
        MenuCmd::ClearHistory => {
            if confirm("确定清空全部剪贴板历史吗？此操作不能撤销。") {
                with_app(|a| a.clear_history());
            }
        }
        MenuCmd::Exit => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        _ => {
            if let Some(Some(msg)) = with_app(|a| a.on_menu(cmd)) {
                message_box(&msg);
            }
        }
    }
}

impl App {
    fn tip(&self) -> String {
        if self.paused { "clipstack（已暂停记录）".into() } else { "clipstack".into() }
    }

    fn schedule_tray_retry(&self) {
        unsafe { SetTimer(Some(self.hwnd), TIMER_TRAY, 2000, None) };
    }

    fn ensure_tray(&self) {
        if tray::ensure(self.hwnd, self.icon, &self.tip()) {
            let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_TRAY) };
        } else {
            self.schedule_tray_retry();
        }
    }

    fn menu_state(&self) -> MenuState {
        MenuState {
            panel_hotkey: self.cfg.hotkeys.show_panel.clone(),
            paused: self.paused,
            autostart: autostart::is_enabled(),
        }
    }

    fn on_menu(&mut self, cmd: MenuCmd) -> Option<String> {
        match cmd {
            MenuCmd::ShowPanel => self.show_panel(),
            MenuCmd::TogglePause => self.toggle_pause(),
            MenuCmd::ToggleAutostart => {
                if let Err(e) = autostart::set(!autostart::is_enabled()) {
                    return Some(e);
                }
            }
            MenuCmd::OpenConfig => tray::open_path(&self.cfg_path, true),
            MenuCmd::ReloadConfig => return self.reload_config(),
            MenuCmd::OpenDataDir => tray::open_path(&self.data_dir, false),
            MenuCmd::ClearHistory | MenuCmd::Exit => {}
        }
        None
    }

    fn register_hotkeys(&mut self) -> Vec<String> {
        for id in self.hotkeys.keys() {
            let _ = unsafe { UnregisterHotKey(Some(self.hwnd), *id) };
        }
        self.hotkeys.clear();
        let hk = &self.cfg.hotkeys;
        let mut wanted = vec![
            (HK_PASTE_PREVIOUS, hk.paste_previous.clone(), Action::PastePrevious, "粘贴上一条".to_string()),
            (HK_SHOW_PANEL, hk.show_panel.clone(), Action::ShowPanel, "打开历史".to_string()),
            (HK_TOGGLE_PAUSE, hk.toggle_pause.clone(), Action::TogglePause, "暂停记录".to_string()),
        ];
        for (i, m) in self.macros.iter().enumerate() {
            wanted.push((HK_MACRO_BASE + i as i32, m.hotkey.clone(), Action::Macro(i), format!("宏 {:?}", m.name)));
        }
        let mut errors = Vec::new();
        for (id, text, action, label) in wanted {
            if text.trim().is_empty() {
                continue;
            }
            match Combo::parse(&text) {
                Err(e) => errors.push(format!("{label}：{e}")),
                Ok(c) => match unsafe { RegisterHotKey(Some(self.hwnd), id, c.hotkey_modifiers(), c.vk as u32) } {
                    Ok(()) => {
                        self.hotkeys.insert(id, action);
                    }
                    Err(_) => errors.push(format!("{label} 的快捷键 {text} 注册失败，可能已被其他程序占用")),
                },
            }
        }
        errors
    }

    fn reload_config(&mut self) -> Option<String> {
        let cfg = match Config::load(&self.cfg_path) {
            Ok(c) => c,
            Err(e) => return Some(format!("配置文件有误，未生效：\n{e}")),
        };
        self.macros = cfg.compile_macros().unwrap_or_default();
        self.store.set_max(cfg.general.max_items);
        self.history.set_max(cfg.general.max_items);
        self.history.replace(self.store.recent(self.history.cap()));
        self.cfg = cfg;
        let errors = self.register_hotkeys();
        if errors.is_empty() {
            tray::notify(self.hwnd, "clipstack", "配置已重新加载");
            None
        } else {
            Some(errors.join("\n"))
        }
    }

    fn cleanup(&mut self) {
        unsafe {
            for id in self.hotkeys.keys() {
                let _ = UnregisterHotKey(Some(self.hwnd), *id);
            }
            let _ = RemoveClipboardFormatListener(self.hwnd);
        }
        self.hotkeys.clear();
        tray::remove(self.hwnd);
    }

    fn on_hotkey(&mut self, id: i32) {
        match self.hotkeys.get(&id).copied() {
            Some(Action::PastePrevious) => self.paste_previous(),
            Some(Action::ShowPanel) => {
                if panel::is_visible() {
                    panel::hide();
                } else {
                    self.show_panel();
                }
            }
            Some(Action::TogglePause) => self.toggle_pause(),
            Some(Action::Macro(i)) => self.run_macro(i),
            None => {}
        }
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        tray::set_tip(self.hwnd, &self.tip());
        tray::notify(self.hwnd, "clipstack", if self.paused { "已暂停记录" } else { "已恢复记录" });
    }

    fn on_clipboard_update(&mut self) {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == self.own_seq || seq == self.last_seq {
            return;
        }
        self.last_seq = seq;
        self.current_recorded = false;
        if self.paused {
            return;
        }
        if let Some(exe) = clip::owner_exe()
            && self.cfg.general.ignore_apps.iter().any(|a| a.eq_ignore_ascii_case(&exe))
        {
            return;
        }
        let opts = ReadOptions { images: self.cfg.general.record_images, files: self.cfg.general.record_files };
        let Some(data) = clip::read(self.hwnd, &self.formats, &opts) else {
            return;
        };
        if data.size() > self.cfg.max_item_bytes() {
            return;
        }
        self.record(data);
    }

    fn record(&mut self, data: ClipData) {
        let entry = Entry { key: data.key(), kind: data.kind(), preview: data.preview(), last_used: now_ms() };
        self.history.push_front(entry.clone());
        self.store.upsert(Record { entry, data });
        self.current_recorded = true;
    }

    fn write_clip(&mut self, data: &ClipData, plain: bool) -> bool {
        let ok = clip::write(self.hwnd, &self.formats, data, plain);
        self.own_seq = unsafe { GetClipboardSequenceNumber() };
        ok
    }

    /// 把第 `index` 条（从 0 开始）写进剪贴板。
    fn put_history(&mut self, index: usize, plain: bool) -> bool {
        let Some(key) = self.history.get(index).map(|e| e.key) else {
            return false;
        };
        match self.store.load(key) {
            Some(data) => self.write_clip(&data, plain),
            None => false,
        }
    }

    /// 按前台程序选粘贴键（终端用 Shift+Insert）并发送。
    fn send_paste(&self) {
        let exe = clip::window_exe(unsafe { GetForegroundWindow() });
        input::send_combo(&self.cfg.paste_combo(exe.as_deref()));
    }

    fn cancel_restore(&self) {
        let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_RESTORE) };
    }

    fn schedule_restore(&self) {
        unsafe { SetTimer(Some(self.hwnd), TIMER_RESTORE, self.cfg.general.restore_delay_ms.max(50), None) };
    }

    /// 把剪贴板恢复成当前内容（history[0]）。
    fn restore_current(&mut self) {
        self.cancel_restore();
        if self.put_history(0, false) {
            self.current_recorded = true;
        }
    }

    /// Ctrl+Shift+V：粘贴上一条，之后把剪贴板恢复成当前内容，Ctrl+V 不受影响。
    fn paste_previous(&mut self) {
        self.cancel_restore();
        let restore = self.current_recorded;
        if !self.put_history(1, false) {
            beep();
            return;
        }
        input::wait_modifiers_released(MODIFIER_TIMEOUT);
        self.send_paste();
        if restore {
            self.schedule_restore();
        }
    }

    fn recent_rows(&self) -> Vec<Row> {
        self.history.iter().take(panel::MAX_ROWS).map(|e| row(e.key, e.preview.clone())).collect()
    }

    fn capture_foreground(&mut self) {
        let mut fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid() {
            // 窗口激活切换瞬间 GetForegroundWindow 可能短暂返回空句柄
            thread::sleep(Duration::from_millis(10));
            fg = unsafe { GetForegroundWindow() };
        }
        let own_pid = unsafe { GetCurrentProcessId() };
        if is_paste_target(fg, own_pid) {
            self.prev_foreground = fg;
        } else if !is_paste_target(self.prev_foreground, own_pid) {
            self.prev_foreground = HWND::default();
        }
    }

    fn show_panel(&mut self) {
        self.ensure_tray();
        self.capture_foreground();
        self.last_query.clear();
        panel::show(self.recent_rows());
    }

    /// 搜索框变化：空查询显示最近的记录，否则走数据库全文索引。
    fn on_panel_query(&mut self) {
        let query = panel::query();
        if query == self.last_query {
            return;
        }
        self.last_query = query;
        let rows = if self.last_query.trim().is_empty() {
            self.recent_rows()
        } else {
            self.store.search(&self.last_query, panel::MAX_ROWS).into_iter().map(|(k, p)| row(k, p)).collect()
        };
        panel::set_rows(rows);
    }

    /// 面板里选中某条：它变成当前内容并粘贴到之前的窗口。
    fn paste_key(&mut self, key: i64, plain: bool) {
        self.cancel_restore();
        let Some(data) = self.store.load(key) else {
            panel::hide();
            beep();
            return;
        };
        if !self.write_clip(&data, plain) {
            panel::hide();
            beep();
            return;
        }
        let now = now_ms();
        self.store.touch(key, now);
        if !self.history.touch(key, now) {
            // 搜索出来的旧条目不在内存缓存里
            self.history.push_front(Entry { key, kind: data.kind(), preview: data.preview(), last_used: now });
        }
        self.current_recorded = true;
        // 趁面板还挡在前台，先把回车或鼠标双击的松键事件收完，再交还焦点
        input::wait_trigger_released(TRIGGER_TIMEOUT);
        if !focus_window(self.prev_foreground) {
            log::write("paste_key: failed to focus target window");
            beep();
            return;
        }
        input::wait_modifiers_released(MODIFIER_TIMEOUT);
        self.send_paste();
    }

    fn delete_key(&mut self, key: i64) {
        self.store.delete(key);
        if self.history.remove(key) {
            // 从数据库补齐缓存（删除命令先于这次查询执行）
            self.history.replace(self.store.recent(self.history.cap()));
        }
    }

    fn clear_history(&mut self) {
        self.history.clear();
        self.store.clear();
        self.current_recorded = false;
    }

    fn run_macro(&mut self, i: usize) {
        let Some(m) = self.macros.get(i).cloned() else {
            return;
        };
        self.cancel_restore();
        let restore = self.current_recorded;
        let mut used_clipboard = false;
        input::wait_modifiers_released(MODIFIER_TIMEOUT);
        for step in &m.steps {
            match step {
                Step::Paste { index, plain } => {
                    if !self.put_history(index - 1, *plain) {
                        log::write(format!("macro {:?}: no history item #{index}", m.name));
                        beep();
                        break;
                    }
                    used_clipboard = true;
                    self.send_paste();
                    thread::sleep(Duration::from_millis(self.cfg.general.macro_paste_delay_ms));
                }
                Step::Key(c) => {
                    input::send_combo(c);
                    thread::sleep(Duration::from_millis(20));
                }
                Step::Text(t) => {
                    input::type_text(t);
                    thread::sleep(Duration::from_millis(20));
                }
                Step::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            }
        }
        if used_clipboard && restore {
            self.schedule_restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_paste_targets_and_matches_same_process() {
        unsafe {
            let own_pid = GetCurrentProcessId();
            assert!(!is_paste_target(HWND::default(), own_pid));

            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            let w1 = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("w1"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap();
            let w2 = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("w2"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap();
            assert!(!is_paste_target(w1, own_pid), "own window must not become paste target");
            assert!(same_target(w1, w2), "windows of same process count as same target");
            assert!(!same_target(HWND::default(), w1));

            if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
                && !tray.is_invalid()
            {
                assert!(!is_paste_target(tray, own_pid), "taskbar must not become paste target");
            }

            let _ = DestroyWindow(w1);
            let _ = DestroyWindow(w2);
        }
    }
}
