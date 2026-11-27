use crate::autostart;
use crate::client::{Event as ClientEvent, Job, WsClient};
use crate::config::{self, Config, HotkeyConfig};
use crate::hotkeys;
use crate::protocol::Device;
use native_windows_gui as nwg;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winapi::shared::windef::{HWND, POINT};
use winapi::shared::winerror::ERROR_ALREADY_EXISTS;
use winapi::um::errhandlingapi::GetLastError;
use winapi::um::processthreadsapi::GetCurrentProcess;
use winapi::um::psapi::EmptyWorkingSet;
use winapi::um::synchapi::CreateMutexW;
use winapi::um::winnt::HANDLE;
use winapi::um::winuser::{
    GetCursorPos, GetKeyState, GetSystemMetrics, KillTimer, MessageBoxW, PostMessageW,
    SetForegroundWindow, SetTimer, TrackPopupMenu, IDYES, MB_ICONQUESTION, MB_YESNO, MOD_ALT,
    MOD_CONTROL, MOD_SHIFT, MOD_WIN, SM_CXSCREEN, SM_CYSCREEN, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_SHIFT, WA_INACTIVE, WM_ACTIVATE,
    WM_APP, WM_CLOSE, WM_HOTKEY, WM_KEYDOWN, WM_NULL, WM_SYSKEYDOWN, WM_TIMER,
};

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static MENU_HANDLE: Cell<nwg::ControlHandle> = const { Cell::new(nwg::ControlHandle::NoHandle) };
    static MENU_OWNER: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(f),
        Err(_) => None,
    })
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Popup {
    window: nwg::Window,
    track: nwg::TrackBar,
    _label: nwg::Label,
    value_label: nwg::Label,
    visible: bool,
}

struct Settings {
    window: nwg::Window,
    combo: nwg::ComboBox<String>,
    hot_up: nwg::TextInput,
    hot_down: nwg::TextInput,
    ws_url: nwg::TextInput,
    autostart: nwg::CheckBox,
    refresh: nwg::Button,
    save: nwg::Button,
    cancel: nwg::Button,
    status: nwg::Label,
    _labels: Vec<nwg::Label>,
    _handler: nwg::EventHandler,
    _raw: Vec<nwg::RawEventHandler>,
}

struct State {
    _mutex: HANDLE,
    config: Config,
    config_path: PathBuf,
    events: Arc<Mutex<Vec<ClientEvent>>>,
    notice: nwg::Notice,
    client: WsClient,
    tray: nwg::TrayNotification,
    _icon: nwg::Icon,
    message_window: nwg::MessageWindow,
    _menu: nwg::Menu,
    menu_settings: nwg::MenuItem,
    menu_exit: nwg::MenuItem,
    popup: Popup,
    settings: Option<Settings>,
    fixtures: Vec<Device>,
    current: u16,
    known: bool,
    pending: Option<u16>,
    last_sent: Instant,
    last_hide: Option<Instant>,
    set_in_flight: bool,
    syncing: bool,
    hotkey_ids: Vec<i32>,
    handlers: Vec<nwg::EventHandler>,
    raw: Vec<nwg::RawEventHandler>,
    last_error: Option<String>,
    hotkey_error: Option<String>,
    settings_hotkeys_suspended: bool,
}

impl State {
    fn on_main_event(&mut self, event: nwg::Event, handle: &nwg::ControlHandle) {
        if event == nwg::Event::OnMousePress(nwg::MousePressEvent::MousePressLeftUp)
            && handle == &self.tray.handle
        {
            self.toggle_popup();
            return;
        }
        if event == nwg::Event::OnContextMenu && handle == &self.tray.handle {
            if let Some(hwnd) = self.message_window.handle.hwnd() {
                unsafe {
                    PostMessageW(hwnd, WM_APP + 1, 0, 0);
                }
            }
            return;
        }
        if event == nwg::Event::OnMenuItemSelected {
            if handle == &self.menu_settings.handle {
                self.open_settings();
            } else if handle == &self.menu_exit.handle {
                if let Some(hwnd) = self.message_window.handle.hwnd() {
                    unsafe {
                        PostMessageW(hwnd, WM_APP + 2, 0, 0);
                    }
                }
            }
            return;
        }
        if event == nwg::Event::OnNotice {
            self.drain_events();
        }
    }

    fn on_popup_event(&mut self, event: nwg::Event, handle: &nwg::ControlHandle) {
        if event == nwg::Event::OnHorizontalScroll && handle == &self.popup.track.handle {
            self.on_slider();
        }
    }

    fn on_settings_event(&mut self, event: nwg::Event, handle: &nwg::ControlHandle) {
        if event == nwg::Event::OnKeyEsc {
            self.hide_settings();
            return;
        }
        let Some(settings) = self.settings.as_ref() else {
            return;
        };
        let is_refresh = handle == &settings.refresh.handle;
        let is_save = handle == &settings.save.handle;
        let is_cancel = handle == &settings.cancel.handle;
        if event != nwg::Event::OnButtonClick {
            return;
        }
        if is_refresh {
            self.refresh_fixtures();
        } else if is_save {
            self.save_settings();
        } else if is_cancel {
            self.hide_settings();
        }
    }

    fn toggle_popup(&mut self) {
        if self.popup.visible {
            self.hide_popup();
            return;
        }
        if self
            .last_hide
            .is_some_and(|hidden| hidden.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        self.show_popup();
    }

    fn show_popup(&mut self) {
        let percent = if let Some(pending) = self.pending {
            pending as usize
        } else if self.known {
            (self.current as f32 / 10.0).round() as usize
        } else {
            0
        };
        self.syncing = true;
        self.popup.track.set_pos(percent);
        self.syncing = false;
        self.popup.value_label.set_text(&format!("{percent}%"));

        let (cursor_x, cursor_y) = nwg::GlobalCursor::position();
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        let x = (cursor_x - 130).clamp(0, (screen_w - 260).max(0));
        let y = (cursor_y - 96).clamp(0, (screen_h - 76).max(0));

        self.popup.window.set_position(x, y);
        self.popup.window.set_visible(true);
        self.popup.window.set_focus();
        if let Some(hwnd) = self.popup.window.handle.hwnd() {
            unsafe {
                SetForegroundWindow(hwnd);
            }
        }
        self.popup.visible = true;
    }

    fn hide_popup(&mut self) {
        if let Some(hwnd) = self.popup.window.handle.hwnd() {
            unsafe {
                KillTimer(hwnd, 1);
            }
        }
        self.flush_pending();
        self.popup.window.set_visible(false);
        self.popup.visible = false;
        self.last_hide = Some(Instant::now());
    }

    fn on_slider(&mut self) {
        if self.syncing {
            return;
        }
        let percent = self.popup.track.pos() as u16;
        self.popup.value_label.set_text(&format!("{percent}%"));
        self.pending = Some(percent);
        if let Some(hwnd) = self.popup.window.handle.hwnd() {
            unsafe {
                SetTimer(hwnd, 1, 120, None);
            }
        }
        if self.last_sent.elapsed() >= Duration::from_millis(120) {
            self.flush_pending();
        }
    }

    fn flush_pending(&mut self) {
        if let Some(percent) = self.pending.take() {
            self.apply_intensity(percent);
        }
    }

    fn apply_intensity(&mut self, percent: u16) {
        let percent = percent.min(100);
        self.current = percent * 10;
        self.known = true;
        self.last_sent = Instant::now();
        self.popup.value_label.set_text(&format!("{percent}%"));
        self.update_tray();
        let Some(node_id) = self.config.node_id.clone() else {
            return;
        };
        if self.set_in_flight {
            self.pending = Some(percent);
            return;
        }
        self.set_in_flight = true;
        self.client.send(Job::SetIntensity { node_id, percent });
    }

    fn on_hotkey(&mut self, id: i32) {
        if !self.known {
            if let Some(node_id) = self.config.node_id.clone() {
                self.client.send(Job::RefreshIntensity { node_id });
            }
            return;
        }
        let step = self.config.step as i32;
        let delta = if id == 1 { step } else { -step };
        let current = (self.current as f32 / 10.0).round() as i32;
        let next = (current + delta).clamp(0, 100) as u16;
        self.pending = None;
        self.apply_intensity(next);
    }

    fn refresh_fixtures(&mut self) {
        self.client.send(Job::RefreshFixtures);
    }

    fn drain_events(&mut self) {
        let events = {
            let mut guard = self.events.lock().expect("event queue");
            std::mem::take(&mut *guard)
        };
        for event in events {
            match event {
                ClientEvent::Fixtures(devices) => {
                    self.last_error = None;
                    self.fixtures = devices
                        .into_iter()
                        .filter(|device| !device.node_id.is_empty())
                        .collect();
                    if let Some(settings) = self.settings.as_ref() {
                        settings.populate(&self.fixtures, &self.config);
                    }
                }
                ClientEvent::Intensity(value) => {
                    self.set_in_flight = false;
                    self.last_error = None;
                    self.current = value.min(1000);
                    self.known = true;
                    if self.popup.visible {
                        let percent = self.current / 10;
                        self.syncing = true;
                        self.popup.track.set_pos(percent as usize);
                        self.syncing = false;
                        self.popup.value_label.set_text(&format!("{percent}%"));
                    }
                    self.update_tray();
                    if let Some(pending) = self.pending.take() {
                        if pending * 10 != self.current {
                            self.apply_intensity(pending);
                        }
                    }
                }
                ClientEvent::Error(message) => {
                    self.set_in_flight = false;
                    self.pending = None;
                    self.last_error = Some(message.clone());
                    self.update_tray();
                }
            }
        }
    }

    fn update_tray(&mut self) {
        let name = self
            .config
            .device_name
            .clone()
            .unwrap_or_else(|| "Amaran".to_string());
        let percent = if self.known { self.current / 10 } else { 0 };
        let mut errors = Vec::new();
        if let Some(error) = self.hotkey_error.as_ref() {
            errors.push(error.clone());
        }
        if let Some(error) = self.last_error.as_ref() {
            errors.push(error.clone());
        }
        let tip = if errors.is_empty() {
            format!("{name} — {percent}%")
        } else {
            format!("{name} — {percent}% · {}", truncate(&errors.join("; "), 48))
        };
        self.tray.set_tip(&tip);
    }

    fn open_settings(&mut self) {
        if self.settings.is_none() {
            match self.build_settings() {
                Ok(settings) => self.settings = Some(settings),
                Err(error) => {
                    self.last_error = Some(error.clone());
                    nwg::modal_error_message(&self.message_window, "Amaran Tray", &error);
                    return;
                }
            }
        }

        if self.fixtures.is_empty() {
            self.client.send(Job::RefreshFixtures);
        }

        self.settings_hotkeys_suspended = true;
        self.unregister_hotkeys();
        let (fixtures, config) = (self.fixtures.clone(), self.config.clone());
        if let Some(settings) = self.settings.as_ref() {
            settings.populate(&fixtures, &config);
            settings.reset_form(&config);
            if let Some(error) = self.hotkey_error.clone() {
                settings.status.set_text(&error);
            } else {
                settings.status.set_text("");
            }
            settings.window.set_visible(true);
            settings.window.set_focus();
        }
    }

    fn hide_settings(&mut self) {
        if self.settings_hotkeys_suspended {
            self.settings_hotkeys_suspended = false;
            let _ = self.register_hotkeys();
        }
        if let Some(settings) = self.settings.as_ref() {
            settings.window.set_visible(false);
            if self.hotkey_error.is_none() {
                settings.status.set_text("");
            }
        }
        self.update_tray();
    }

    fn save_settings(&mut self) {
        let Some(settings) = self.settings.as_ref() else {
            return;
        };
        let Some(index) = settings.combo.selection() else {
            nwg::modal_error_message(&settings.window, "Amaran Tray", "Сначала выбери лампу.");
            return;
        };
        let Some(device) = self.fixtures.get(index).cloned() else {
            nwg::modal_error_message(&settings.window, "Amaran Tray", "Лампа не найдена.");
            return;
        };

        let increase = settings.hot_up.text();
        let decrease = settings.hot_down.text();
        if increase.eq_ignore_ascii_case(&decrease) {
            nwg::modal_error_message(
                &settings.window,
                "Amaran Tray",
                "Хоткеи +10% и −10% должны различаться.",
            );
            return;
        }
        if let Err(error) = hotkeys::parse(&increase) {
            nwg::modal_error_message(&settings.window, "Amaran Tray", &format!("Хоткей +10%: {error}"));
            return;
        }
        if let Err(error) = hotkeys::parse(&decrease) {
            nwg::modal_error_message(&settings.window, "Amaran Tray", &format!("Хоткей −10%: {error}"));
            return;
        }

        let ws_url = settings.ws_url.text();
        let autostart_checked = settings.autostart.check_state() == nwg::CheckBoxState::Checked;
        let old_url = self.config.ws_url.clone();
        let old_autostart = self.config.autostart;

        let mut next = self.config.clone();
        next.node_id = Some(device.node_id.clone());
        next.device_name = Some(device.display_name());
        next.hotkeys = HotkeyConfig {
            increase,
            decrease,
        };
        next.ws_url = ws_url.clone();
        next.autostart = autostart_checked;

        if let Ok(exe) = std::env::current_exe() {
            if let Err(error) = autostart::set_enabled(autostart_checked, &exe) {
                nwg::modal_error_message(
                    &settings.window,
                    "Amaran Tray",
                    &format!("Не удалось изменить автозапуск: {error}"),
                );
                return;
            }
        }
        if let Err(error) = next.save(&self.config_path) {
            if let Ok(exe) = std::env::current_exe() {
                let _ = autostart::set_enabled(old_autostart, &exe);
            }
            nwg::modal_error_message(
                &settings.window,
                "Amaran Tray",
                &format!("Не удалось сохранить конфиг: {error}"),
            );
            return;
        }

        self.config = next;

        if ws_url != old_url {
            let events = self.events.clone();
            let sender = self.notice.sender();
            self.client = WsClient::new(ws_url, move |event| {
                events.lock().expect("event queue").push(event);
                sender.notice();
            });
        }

        self.register_hotkeys();
        if self.hotkey_error.is_some() {
            self.unregister_hotkeys();
            self.settings_hotkeys_suspended = true;
            self.known = false;
            self.set_in_flight = false;
            self.pending = None;
            if let Some(node_id) = self.config.node_id.clone() {
                self.client.send(Job::RefreshIntensity { node_id });
            }
            self.set_hotkey_status("Сохранено, но ");
            self.update_tray();
            return;
        }
        self.settings_hotkeys_suspended = false;
        self.known = false;
        self.set_in_flight = false;
        self.pending = None;
        if let Some(node_id) = self.config.node_id.clone() {
            self.client.send(Job::RefreshIntensity { node_id });
        }
        self.update_tray();
        self.hide_settings();
    }

    fn set_hotkey_status(&mut self, prefix: &str) {
        if let Some(error) = self.hotkey_error.clone() {
            if let Some(settings) = self.settings.as_ref() {
                settings.status.set_text(&format!("{prefix}{error}"));
            }
        }
    }

    fn unregister_hotkeys(&mut self) {
        if let Some(hwnd) = self.message_window.handle.hwnd() {
            for id in self.hotkey_ids.drain(..) {
                hotkeys::unregister(hwnd, id);
            }
        }
    }

    fn register_hotkeys(&mut self) -> Vec<String> {
        let Some(hwnd) = self.message_window.handle.hwnd() else {
            let message = "нет окна сообщений".to_string();
            self.hotkey_error = Some(message.clone());
            return vec![message];
        };
        self.unregister_hotkeys();
        let bindings = [
            (1, self.config.hotkeys.increase.clone()),
            (2, self.config.hotkeys.decrease.clone()),
        ];
        let mut errors = Vec::new();
        for (id, text) in bindings {
            match hotkeys::parse(&text) {
                Ok(hotkey) => {
                    if hotkeys::register(hwnd, id, hotkey) {
                        self.hotkey_ids.push(id);
                    } else {
                        errors.push(format!("хоткей занят: {text}"));
                    }
                }
                Err(error) => {
                    errors.push(format!("хоткей {text}: {error}"));
                }
            }
        }
        if errors.is_empty() {
            self.hotkey_error = None;
        } else {
            let message = errors.join("; ");
            self.hotkey_error = Some(message.clone());
            if let Some(settings) = self.settings.as_ref() {
                settings.status.set_text(&message);
            }
        }
        errors
    }

    fn capture_hotkey(&mut self, target_plus: bool, vk: u32) {
        if vk == VK_ESCAPE as u32 {
            return;
        }
        let modifiers = unsafe {
            let mut modifiers: u32 = 0;
            if GetKeyState(VK_CONTROL) < 0 {
                modifiers |= MOD_CONTROL as u32;
            }
            if GetKeyState(VK_MENU) < 0 {
                modifiers |= MOD_ALT as u32;
            }
            if GetKeyState(VK_SHIFT) < 0 {
                modifiers |= MOD_SHIFT as u32;
            }
            if GetKeyState(VK_LWIN) < 0 {
                modifiers |= MOD_WIN as u32;
            }
            modifiers
        };
        let text = hotkeys::format(modifiers, vk);
        if let Some(settings) = self.settings.as_ref() {
            if target_plus {
                settings.hot_up.set_text(&text);
            } else {
                settings.hot_down.set_text(&text);
            }
        }
    }

    fn build_settings(&self) -> Result<Settings, String> {
        let mut window = Default::default();
        nwg::Window::builder()
            .flags(nwg::WindowFlags::WINDOW)
            .size((440, 300))
            .title("Amaran Tray — настройки")
            .center(true)
            .build(&mut window)
            .map_err(|e| e.to_string())?;

        let mut label_lamp = Default::default();
        nwg::Label::builder()
            .text("Лампа:")
            .position((12, 16))
            .size((84, 20))
            .parent(&window)
            .build(&mut label_lamp)
            .map_err(|e| e.to_string())?;

        let mut combo = Default::default();
        nwg::ComboBox::builder()
            .collection(Vec::<String>::new())
            .position((100, 14))
            .size((320, 200))
            .parent(&window)
            .build(&mut combo)
            .map_err(|e| e.to_string())?;

        let mut label_up = Default::default();
        nwg::Label::builder()
            .text("Хоткей +10%:")
            .position((12, 52))
            .size((104, 20))
            .parent(&window)
            .build(&mut label_up)
            .map_err(|e| e.to_string())?;

        let mut hot_up = Default::default();
        nwg::TextInput::builder()
            .text(&self.config.hotkeys.increase)
            .readonly(true)
            .position((120, 50))
            .size((300, 24))
            .parent(&window)
            .build(&mut hot_up)
            .map_err(|e| e.to_string())?;

        let mut label_down = Default::default();
        nwg::Label::builder()
            .text("Хоткей −10%:")
            .position((12, 84))
            .size((104, 20))
            .parent(&window)
            .build(&mut label_down)
            .map_err(|e| e.to_string())?;

        let mut hot_down = Default::default();
        nwg::TextInput::builder()
            .text(&self.config.hotkeys.decrease)
            .readonly(true)
            .position((120, 82))
            .size((300, 24))
            .parent(&window)
            .build(&mut hot_down)
            .map_err(|e| e.to_string())?;

        let mut label_url = Default::default();
        nwg::Label::builder()
            .text("WS URL:")
            .position((12, 116))
            .size((104, 20))
            .parent(&window)
            .build(&mut label_url)
            .map_err(|e| e.to_string())?;

        let mut ws_url = Default::default();
        nwg::TextInput::builder()
            .text(&self.config.ws_url)
            .position((120, 114))
            .size((300, 24))
            .parent(&window)
            .build(&mut ws_url)
            .map_err(|e| e.to_string())?;

        let mut autostart = Default::default();
        nwg::CheckBox::builder()
            .text("Запускать с Windows")
            .check_state(if self.config.autostart {
                nwg::CheckBoxState::Checked
            } else {
                nwg::CheckBoxState::Unchecked
            })
            .position((120, 148))
            .size((300, 24))
            .parent(&window)
            .build(&mut autostart)
            .map_err(|e| e.to_string())?;

        let mut refresh = Default::default();
        nwg::Button::builder()
            .text("Обновить список")
            .position((12, 190))
            .size((140, 30))
            .parent(&window)
            .build(&mut refresh)
            .map_err(|e| e.to_string())?;

        let mut save = Default::default();
        nwg::Button::builder()
            .text("Сохранить")
            .position((210, 190))
            .size((100, 30))
            .parent(&window)
            .build(&mut save)
            .map_err(|e| e.to_string())?;

        let mut cancel = Default::default();
        nwg::Button::builder()
            .text("Отмена")
            .position((320, 190))
            .size((100, 30))
            .parent(&window)
            .build(&mut cancel)
            .map_err(|e| e.to_string())?;

        let mut status = Default::default();
        nwg::Label::builder()
            .text("")
            .position((12, 232))
            .size((410, 20))
            .parent(&window)
            .build(&mut status)
            .map_err(|e| e.to_string())?;

        let labels = vec![label_lamp, label_up, label_down, label_url];

        window.set_visible(false);

        let handler = nwg::full_bind_event_handler(&window.handle, move |event, _, handle| {
            with_state(|state| state.on_settings_event(event, &handle));
        });

        let mut raw = Vec::new();
        if let Ok(handler) = nwg::bind_raw_event_handler(&window.handle, 0x20001, |_, msg, _, _| {
            if msg == WM_CLOSE {
                with_state(|state| state.hide_settings());
                Some(0)
            } else {
                None
            }
        }) {
            raw.push(handler);
        }

        for (target_plus, input) in [(true, &hot_up), (false, &hot_down)] {
            let handler_id = if target_plus { 0x20002 } else { 0x20003 };
            if let Ok(handler) =
                nwg::bind_raw_event_handler(&input.handle, handler_id, move |_, msg, wparam, _| {
                    if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                        let vk = wparam as u32;
                        if !is_modifier(vk) {
                            with_state(|state| state.capture_hotkey(target_plus, vk));
                        }
                        return Some(0);
                    }
                    None
                })
            {
                raw.push(handler);
            }
        }

        Ok(Settings {
            window,
            combo,
            hot_up,
            hot_down,
            ws_url,
            autostart,
            refresh,
            save,
            cancel,
            status,
            _labels: labels,
            _handler: handler,
            _raw: raw,
        })
    }
}

impl Settings {
    fn populate(&self, fixtures: &[Device], config: &Config) {
        let names: Vec<String> = fixtures
            .iter()
            .map(|device| device.display_name())
            .collect();
        self.combo.set_collection(names);
        if let Some(node_id) = config.node_id.as_ref() {
            if let Some(index) = fixtures.iter().position(|device| &device.node_id == node_id) {
                self.combo.set_selection(Some(index));
                return;
            }
        }
        if !fixtures.is_empty() {
            self.combo.set_selection(Some(0));
        }
    }

    fn reset_form(&self, config: &Config) {
        self.ws_url.set_text(&config.ws_url);
        self.hot_up.set_text(&config.hotkeys.increase);
        self.hot_down.set_text(&config.hotkeys.decrease);
        self.autostart
            .set_check_state(if config.autostart {
                nwg::CheckBoxState::Checked
            } else {
                nwg::CheckBoxState::Unchecked
            });
    }
}

fn is_modifier(vk: u32) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}

fn trim_working_set() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

fn load_icon() -> nwg::Icon {
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("icon.ico")));
    if let Some(path) = path {
        if let Some(text) = path.to_str() {
            if let Ok(icon) = nwg::Icon::from_file(text, false) {
                return icon;
            }
        }
    }
    nwg::Icon::from_system(nwg::OemIcon::Sample)
}

pub fn run() {
    nwg::init().expect("nwg init failed");
    let _ = nwg::Font::set_global_family("Segoe UI");

    let mutex_name = wide("Local\\AmaranTray");
    let mutex = unsafe { CreateMutexW(std::ptr::null_mut(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    let config_path = config::config_path();
    let mut config = Config::load(&config_path);
    if config.asked_autostart && !autostart::is_enabled() {
        config.autostart = false;
    }

    let mut message_window = Default::default();
    nwg::MessageWindow::builder()
        .build(&mut message_window)
        .expect("message window");

    let icon = load_icon();

    let mut tray = Default::default();
    nwg::TrayNotification::builder()
        .parent(&message_window)
        .icon(Some(&icon))
        .tip(Some("Amaran Tray"))
        .build(&mut tray)
        .expect("tray icon");

    let mut menu = Default::default();
    nwg::Menu::builder()
        .popup(true)
        .parent(&message_window)
        .build(&mut menu)
        .expect("tray menu");

    let mut menu_settings = Default::default();
    nwg::MenuItem::builder()
        .text("Настройки...")
        .parent(&menu)
        .build(&mut menu_settings)
        .expect("settings menu item");

    let mut menu_exit = Default::default();
    nwg::MenuItem::builder()
        .text("Выход")
        .parent(&menu)
        .build(&mut menu_exit)
        .expect("exit menu item");

    MENU_HANDLE.with(|cell| cell.set(menu.handle));
    MENU_OWNER.with(|cell| {
        cell.set(
            message_window
                .handle
                .hwnd()
                .unwrap_or(std::ptr::null_mut()),
        )
    });

    let mut popup_window = Default::default();
    nwg::Window::builder()
        .flags(nwg::WindowFlags::POPUP)
        .size((260, 76))
        .position((0, 0))
        .title("Amaran")
        .build(&mut popup_window)
        .expect("popup window");
    popup_window.set_visible(false);

    let mut popup_label = Default::default();
    nwg::Label::builder()
        .text("Яркость")
        .position((12, 8))
        .size((120, 20))
        .parent(&popup_window)
        .build(&mut popup_label)
        .expect("popup label");

    let mut popup_value = Default::default();
    nwg::Label::builder()
        .text("--")
        .position((200, 8))
        .size((48, 20))
        .parent(&popup_window)
        .build(&mut popup_value)
        .expect("popup value label");

    let mut track = Default::default();
    nwg::TrackBar::builder()
        .parent(&popup_window)
        .position((12, 34))
        .size((236, 28))
        .range(Some(0usize..100))
        .pos(Some(0))
        .build(&mut track)
        .expect("brightness slider");

    let mut notice = Default::default();
    nwg::Notice::builder()
        .parent(&message_window)
        .build(&mut notice)
        .expect("notice");

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_worker = events.clone();
    let notice_for_worker = notice.sender();
    let client = WsClient::new(config.ws_url.clone(), move |event| {
        events_for_worker
            .lock()
            .expect("event queue")
            .push(event);
        notice_for_worker.notice();
    });

    STATE.with(|cell| {
        *cell.borrow_mut() = Some(State {
            _mutex: mutex,
            config,
            config_path,
            events: events.clone(),
            notice,
            client,
            tray,
            _icon: icon,
            message_window,
            _menu: menu,
            menu_settings,
            menu_exit,
            popup: Popup {
                window: popup_window,
                track,
                _label: popup_label,
                value_label: popup_value,
                visible: false,
            },
            settings: None,
            fixtures: Vec::new(),
            current: 0,
            known: false,
            pending: None,
            last_sent: Instant::now() - Duration::from_secs(1),
            last_hide: None,
            set_in_flight: false,
            syncing: false,
            hotkey_ids: Vec::new(),
            handlers: Vec::new(),
            raw: Vec::new(),
            last_error: None,
            hotkey_error: None,
            settings_hotkeys_suspended: false,
        });
    });

    let main_handler = {
        let handle = with_state(|state| state.message_window.handle).expect("state");
        nwg::full_bind_event_handler(&handle, move |event, _, handle| {
            with_state(|state| state.on_main_event(event, &handle));
        })
    };
    with_state(|state| state.handlers.push(main_handler));

    let popup_handler = {
        let handle = with_state(|state| state.popup.window.handle).expect("state");
        nwg::full_bind_event_handler(&handle, move |event, _, handle| {
            with_state(|state| state.on_popup_event(event, &handle));
        })
    };
    with_state(|state| state.handlers.push(popup_handler));

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.popup.window.handle, 0x10001, |_, msg, wparam, _| {
                if msg == WM_ACTIVATE && (wparam as u32 & 0xFFFF) == WA_INACTIVE as u32 {
                    with_state(|state| state.hide_popup());
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.popup.track.handle, 0x10002, |_, msg, wparam, _| {
                if msg == WM_KEYDOWN && wparam as u32 == VK_ESCAPE as u32 {
                    with_state(|state| state.hide_popup());
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.popup.window.handle, 0x10004, |hwnd, msg, wparam, _| {
                if msg == WM_TIMER && wparam == 1 {
                    with_state(|state| state.flush_pending());
                    unsafe {
                        KillTimer(hwnd, 1);
                    }
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.popup.window.handle, 0x10006, |_, msg, wparam, _| {
                if msg == WM_KEYDOWN && wparam as u32 == VK_ESCAPE as u32 {
                    with_state(|state| state.hide_popup());
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.message_window.handle, 0x10003, |_, msg, wparam, _| {
                if msg == WM_HOTKEY {
                    let id = wparam as i32;
                    with_state(|state| state.on_hotkey(id));
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.message_window.handle, 0x10005, |_, msg, _, _| {
                if msg == WM_APP + 1 {
                    let (owner, hmenu) = MENU_HANDLE.with(|cell| match cell.get() {
                        nwg::ControlHandle::PopMenu(hwnd, hmenu) => (hwnd, hmenu),
                        nwg::ControlHandle::Menu(_, hmenu) => {
                            (MENU_OWNER.with(|owner| owner.get()), hmenu)
                        }
                        _ => (std::ptr::null_mut(), std::ptr::null_mut()),
                    });
                    if !owner.is_null() && !hmenu.is_null() {
                        unsafe {
                            let mut point = POINT { x: 0, y: 0 };
                            GetCursorPos(&mut point);
                            SetForegroundWindow(owner);
                            TrackPopupMenu(
                                hmenu,
                                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                                point.x,
                                point.y,
                                0,
                                owner,
                                std::ptr::null(),
                            );
                            PostMessageW(owner, WM_NULL, 0, 0);
                        }
                    }
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(raw) =
            nwg::bind_raw_event_handler(&state.message_window.handle, 0x10007, |_, msg, _, _| {
                if msg == WM_APP + 2 {
                    nwg::stop_thread_dispatch();
                    return Some(0);
                }
                None
            })
        {
            state.raw.push(raw);
        }
    });

    with_state(|state| {
        if let Ok(settings) = state.build_settings() {
            state.settings = Some(settings);
        }
    });

    with_state(|state| {
        if !state.config.asked_autostart {
            let text = wide("Добавить Amaran Tray в автозапуск?");
            let title = wide("Amaran Tray");
            let answer = unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_YESNO | MB_ICONQUESTION,
                )
            };
            state.config.autostart = answer == IDYES;
            state.config.asked_autostart = true;
            if let Ok(exe) = std::env::current_exe() {
                let _ = autostart::set_enabled(state.config.autostart, &exe);
            }
            let _ = state.config.save(&state.config_path);
        }

        let _ = state.register_hotkeys();
        state.update_tray();
        state.client.send(Job::RefreshFixtures);

        if let Some(node_id) = state.config.node_id.clone() {
            state.client.send(Job::RefreshIntensity { node_id });
        } else {
            state.open_settings();
        }
    });

    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        trim_working_set();
    });

    nwg::dispatch_thread_events();
}
