//! Windows：优先用 airhand-dock 经 usbip-win2 插上的 USB HID 键鼠。
//!
//! 每个会话已有自己的注入线程（见 `thread`）。共用一套设备和按键计数，在同一把锁下按顺序交给
//! USB 或 SendInput，不再另排一个取消不了的输入队列。按下时选定路径，松开时仍走原路。

mod usb;
mod window;
pub(super) use window::WindowInput;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use airhand_dock::usb::LinkEvent;
use airhand_dock::{KeyboardMouse, UsbDevice};
use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton};
use tracing::warn;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_CAPITAL,
    GetAsyncKeyState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use super::keymap::{self, Key, WinKey};

/// 拦截本机键鼠时只放过带这个 dwExtraInfo 的 SendInput，见 `host::virtual_display::block`。
pub(crate) const INJECTED: usize = 0x4169_7248; // "AirH"

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Control {
    Key(Key),
    Button(MouseButton),
}

impl Control {
    fn hid(self, device: &KeyboardMouse, down: bool) -> bool {
        match self {
            Self::Key(key) => key.hid.is_some_and(|k| device.key(k, down)),
            Self::Button(button) => {
                let id = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 3,
                    MouseButton::Back => 4,
                    MouseButton::Forward => 5,
                    MouseButton::Unknown(_) => return false,
                };
                device.button(id, down)
            }
        }
    }

    fn fallback(self, down: bool) -> INPUT {
        match self {
            Self::Key(key) => {
                let up = if down {
                    KEYBD_EVENT_FLAGS(0)
                } else {
                    KEYEVENTF_KEYUP
                };
                match key.win {
                    WinKey::Scan(sc, ext) => {
                        let ext = if ext {
                            KEYEVENTF_EXTENDEDKEY
                        } else {
                            KEYBD_EVENT_FLAGS(0)
                        };
                        keybd(0, sc, KEYEVENTF_SCANCODE | ext | up)
                    }
                    WinKey::Vk(vk) => keybd(vk, 0, up),
                }
            }
            Self::Button(button) => {
                let (press, release, data) = match button {
                    MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                    MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                    MouseButton::Unknown(_) => unreachable!("filtered in handle"),
                };
                mouse(if down { press } else { release }, 0, 0, data)
            }
        }
    }
}

struct Held {
    sessions: usize,
    usb: bool,
}

struct UsbInput {
    device: KeyboardMouse,
    _keep: mpsc::Sender<()>,
}

struct Shared {
    usb: Option<UsbInput>,
    held: HashMap<Control, Held>,
}

static ACTIVE: Mutex<Weak<Mutex<Shared>>> = Mutex::new(Weak::new());

/// 只探测已确认会话接入的设备，不为屏保插设备。这里不能用 `usb::allowed`：
/// 屏保要先确认 Windows 已在读 HID，才可以撤掉会拦住它的钩子。
pub(crate) fn usb_ready() -> bool {
    if !usb::active_console() {
        return false;
    }
    let active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
    active.is_some_and(|shared| {
        let shared = shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.usb_ready()
    })
}

impl Shared {
    fn get() -> Arc<Mutex<Self>> {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = active.upgrade() {
            return existing;
        }
        let shared = Arc::new_cyclic(|owner| {
            Mutex::new(Self::new(crate::host::usb_keyboard_mouse(), |device| {
                usb::start(device, owner.clone())
            }))
        });
        *active = Arc::downgrade(&shared);
        shared
    }

    fn new(use_usb: bool, start: impl FnOnce(KeyboardMouse) -> mpsc::Sender<()>) -> Self {
        // 有些游戏在键鼠拔掉时会丢失本机手柄。关闭时连插拔线程也不启动（#225）。
        let usb = use_usb.then(|| {
            let device = KeyboardMouse::new();
            UsbInput {
                _keep: start(device.clone()),
                device,
            }
        });
        Self {
            usb,
            held: HashMap::new(),
        }
    }

    fn device(&self) -> Option<&KeyboardMouse> {
        self.usb.as_ref().map(|usb| &usb.device)
    }

    fn usb_ready(&self) -> bool {
        self.device().is_some_and(KeyboardMouse::is_ready)
    }

    /// 读请求被取消、USB/IP 连接却还在时，`is_ready` 仍为真（#282）。
    /// 持有共享锁时不会再入队，留够时间让正常的读端取走最多 128 份报告。
    fn drain_usb(&mut self) {
        let Some(device) = self.device() else {
            return;
        };
        if device.wait_idle(Duration::from_millis(150)) {
            return;
        }
        // 拔设备是异步的，不能等到真正断开才清空队列，否则恢复读取时会重放旧输入。
        // 只重置这个即将丢弃的 HID 的内部状态，不重置共用的 dock。
        device.device().device().on_link(LinkEvent::Reset);
        self.usb = None;
        // 不重放按下。后续的重复、松开继续共用原来的会话计数，但不再依赖旧设备。
        for held in self.held.values_mut() {
            held.usb = false;
        }
        warn!(
            "USB keyboard and mouse reports stalled, using SendInput until all controllers disconnect"
        );
    }

    /// 同一个键要等最后一个按着它的会话松开。返回需要交给 SendInput 的事件。
    fn change(
        &mut self,
        own: &mut HashSet<Control>,
        key: Control,
        down: bool,
        allow_usb: bool,
    ) -> Option<INPUT> {
        if !down {
            return if own.remove(&key) {
                self.release(key)
            } else {
                None
            };
        }
        let first = own.insert(key);
        if let Some(held) = self.held.get_mut(&key) {
            if first {
                held.sessions += 1;
            } else if !held.usb && matches!(key, Control::Key(_)) {
                // USB 键盘的按住重复由 Windows 产生；兼容路径仍用控制端发来的重复。
                return Some(key.fallback(true));
            }
            return None;
        }
        let usb = allow_usb && self.device().is_some_and(|device| key.hid(device, true));
        self.held.insert(key, Held { sessions: 1, usb });
        (!usb).then(|| key.fallback(true))
    }

    fn release(&mut self, key: Control) -> Option<INPUT> {
        let held = self.held.get_mut(&key)?;
        held.sessions -= 1;
        if held.sessions != 0 {
            return None;
        }
        let usb = held.usb;
        self.held.remove(&key);
        // 即使中途开了防窥也要在原设备上松开（钩子放过松开事件）；设备断了则补一个软件松开。
        // 不能只把松开排入队列就忘掉它：若恰好这时停读，丢弃积压报告后会粘键。
        if usb && self.device().is_some_and(|device| key.hid(device, false)) {
            self.drain_usb();
            // 中途断开或重置也会清空队列，但 Windows 未必取到了松开。
            if self.usb_ready() {
                return None;
            }
        }
        Some(key.fallback(false))
    }
}

#[derive(Default)]
pub struct WinInjector {
    shared: Option<Arc<Mutex<Shared>>>,
    own: HashSet<Control>,
    batch: Vec<INPUT>,
}

impl WinInjector {
    /// 握手经控制端确认之后提前插好，重放的握手不引起插拔。
    pub(super) fn prepare(&mut self) {
        self.shared.get_or_insert_with(Shared::get);
    }

    pub fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        let shared = self.shared.get_or_insert_with(Shared::get);
        let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
        // SendInput 也必须跟随当前输入桌面。
        let on_desktop = crate::host::desktop::follow();
        let allow_usb = shared.usb.is_some() && usb::allowed(on_desktop);
        for ev in events {
            let device = shared.device().filter(|_| allow_usb);
            match ev {
                InputEvent::MouseMove { x, y, .. } => {
                    let (nx, ny, single) = to_absolute(display, *x, *y);
                    // 标准 HID 绝对鼠标没有 MOUSE_VIRTUAL_DESKTOP 标志，多屏按原来的整个虚拟桌面定位。
                    if !(single && device.is_some_and(|d| d.move_absolute(nx, ny))) {
                        self.batch.push(mouse(
                            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                            nx.into(),
                            ny.into(),
                            0,
                        ));
                    }
                }
                InputEvent::MouseDelta { dx, dy } => {
                    if let Some(device) = device
                        && let (Ok(x), Ok(y)) = ((*dx).try_into(), (*dy).try_into())
                        && device.move_relative(x, y)
                    {
                        continue;
                    }
                    // 超出 HID 有符号 16 位范围的合并移动也不截断。
                    self.batch.push(mouse(MOUSEEVENTF_MOVE, *dx, *dy, 0));
                }
                InputEvent::MouseButton { button, down } => {
                    if button.is_known() {
                        self.batch.extend(shared.change(
                            &mut self.own,
                            Control::Button(*button),
                            *down,
                            allow_usb,
                        ));
                    }
                }
                InputEvent::Wheel { dx, dy } => {
                    if device.is_some_and(|d| d.scroll(*dx, *dy)) {
                        continue;
                    }
                    if *dy != 0 {
                        self.batch
                            .push(mouse(MOUSEEVENTF_WHEEL, 0, 0, *dy as i32 as u32));
                    }
                    if *dx != 0 {
                        self.batch
                            .push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, *dx as i32 as u32));
                    }
                }
                InputEvent::Key { code, down } => {
                    if let Some(k) = keymap::lookup(code) {
                        self.batch.extend(shared.change(
                            &mut self.own,
                            Control::Key(k),
                            *down,
                            allow_usb,
                        ));
                    }
                }
                // 锁定键的状态要在注入线程上设（只有它在输入桌面上），攒着的先发出去：
                // 这个事件和它后面的事件之间不能插队
                InputEvent::Locks { caps } => {
                    flush(shared.device(), &mut self.batch);
                    set_caps(*caps, shared.device(), allow_usb);
                }
                // HID 只能表示物理键；输入法提交的文字不能按某种键盘布局猜成按键。
                InputEvent::Text { text } => {
                    for unit in text.encode_utf16() {
                        self.batch.push(keybd(0, unit, KEYEVENTF_UNICODE));
                        self.batch
                            .push(keybd(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                    }
                }
                InputEvent::ReleaseAll => release(&mut shared, &mut self.own, &mut self.batch),
                InputEvent::Touch { .. }
                | InputEvent::System { .. }
                | InputEvent::Gamepad { .. }
                | InputEvent::GamepadRemoved { .. } => {}
            }
            flush(shared.device(), &mut self.batch);
        }
    }

    pub fn release_all(&mut self) {
        if let Some(shared) = &self.shared
            && !self.own.is_empty()
        {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            crate::host::desktop::follow();
            release(&mut shared, &mut self.own, &mut self.batch);
            flush(shared.device(), &mut self.batch);
        }
    }
}

fn release(shared: &mut Shared, own: &mut HashSet<Control>, batch: &mut Vec<INPUT>) {
    batch.extend(own.drain().filter_map(|key| shared.release(key)));
    if shared.held.is_empty()
        && let Some(device) = shared.device()
    {
        device.release_all();
    }
}

fn flush(device: Option<&KeyboardMouse>, batch: &mut Vec<INPUT>) {
    if !batch.is_empty() {
        // 不让文字等软件事件抢在还排着的 USB 按键之前。
        if let Some(device) = device {
            device.wait_idle(Duration::from_millis(20));
        }
        crate::host::dpi_aware(|| unsafe {
            SendInput(batch, std::mem::size_of::<INPUT>() as i32);
        });
        batch.clear();
    }
}

/// 自己记着 Caps Lock 该是什么状态。
///
/// `GetAsyncKeyState` 对**注入**的 Caps Lock 不可靠（实测注入生效了、读回来还是旧值），拿它判断
/// "是不是已经一样"会每次按键都再翻一遍。所以第一次用读到的值打底，之后只信自己翻过的那几下
static CAPS_SHADOW: Mutex<Option<bool>> = Mutex::new(None);

/// 这个桌面的 Caps Lock 现在开着没有（只用来给影子状态打底）
fn caps_lock() -> bool {
    unsafe { (GetAsyncKeyState(VK_CAPITAL.0 as i32) & 1) != 0 }
}

/// 把 Caps Lock 调成 `on`：已经是就不动，不是就按一下真键盘的 Caps Lock——和真按一下一样，
/// 全局状态跟着翻，被控端键盘上的灯也变。控制端的 Caps Lock 和这里的本来就互不相干
/// （见 [`InputEvent::Locks`]）。
fn set_caps(on: bool, device: Option<&KeyboardMouse>, allow_usb: bool) {
    let mut shadow = CAPS_SHADOW.lock().unwrap_or_else(|e| e.into_inner());
    let current = *shadow.get_or_insert_with(caps_lock);
    if current == on {
        return;
    }
    let Some(k) = keymap::lookup("CapsLock") else {
        return;
    };
    let caps_key = Control::Key(k);
    // HID 键盘优先：和真的插一把键盘一样，锁定状态和灯都跟着变
    let done = allow_usb && device.is_some_and(|d| caps_key.hid(d, true) && caps_key.hid(d, false));
    if !done {
        let batch = [caps_key.fallback(true), caps_key.fallback(false)];
        unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
    }
    *shadow = Some(on);
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED,
            },
        },
    }
}

fn keybd(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECTED,
            },
        },
    }
}

/// 显示器内的归一化坐标 → 虚拟桌面绝对坐标（0..=65535），以及是否只有一块屏。
fn to_absolute(d: &DisplayInfo, x: f32, y: f32) -> (u16, u16, bool) {
    let (vx, vy, vw, vh, single) = crate::host::dpi_aware(|| unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CMONITORS) == 1,
        )
    });
    let px = d.x as f64 + x.clamp(0.0, 1.0) as f64 * (d.width.max(1) - 1) as f64;
    let py = d.y as f64 + y.clamp(0.0, 1.0) as f64 * (d.height.max(1) - 1) as f64;
    let nx = ((px - vx as f64) * 65535.0 / (vw - 1) as f64).round() as u16;
    let ny = ((py - vy as f64) * 65535.0 / (vh - 1) as f64).round() as u16;
    (nx, ny, single)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// 不往本机注入。直接读虚拟设备的中断端点，兼容路径只检查 SendInput 将收到的参数。
    fn output() -> Shared {
        Shared::new(true, |_| mpsc::channel().0)
    }

    fn read(shared: &Shared) -> Option<Vec<u8>> {
        poll(shared.device()?)
    }

    fn poll(device: &KeyboardMouse) -> Option<Vec<u8>> {
        let mut data = [0; 32];
        device
            .device()
            .device()
            .poll_in(0x81, &mut data)
            .map(|n| data[..n].to_vec())
    }

    // 松开时注入器会等报告被取走，模拟 Windows 在另一个线程上读。
    fn read_next(shared: &Shared) -> std::thread::JoinHandle<Vec<u8>> {
        let device = shared.device().unwrap().clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            loop {
                if let Some(report) = poll(&device) {
                    return report;
                }
                assert!(start.elapsed() < Duration::from_secs(2), "no HID report");
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    }

    #[test]
    #[ignore = "requires usbip-win2; attaches an idle keyboard and mouse, sends no input"]
    fn plugs_one_keyboard_and_mouse_until_the_last_session_ends() {
        let mut a = WinInjector::default();
        let mut b = WinInjector::default();
        a.prepare();
        b.prepare();
        let shared = a.shared.as_ref().unwrap();
        assert!(Arc::ptr_eq(shared, b.shared.as_ref().unwrap()));
        let device = shared.lock().unwrap().device().unwrap().clone();
        let start = Instant::now();
        while !device.is_ready() {
            assert!(start.elapsed() < Duration::from_secs(15), "no HID reader");
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("keyboard and mouse ready after {:?}", start.elapsed());
        assert_eq!(usb_ready(), usb::active_console());
        drop(a);
        assert!(device.is_ready());
        drop(b);
        assert!(!usb_ready());
        let end = Instant::now();
        while device.device().is_connected() {
            assert!(end.elapsed() < Duration::from_secs(5), "still attached");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn software_only_never_plugs_usb_and_shares_held_controls() {
        let mut out = Shared::new(false, |_| panic!("started the USB input thread"));
        assert!(out.device().is_none());
        let mut a = HashSet::new();
        let mut b = HashSet::new();
        let key = Control::Key(keymap::lookup("KeyA").unwrap());
        let button = Control::Button(MouseButton::Left);
        // 即使在可用 USB 的物理控制台，也只用带记号的 SendInput。
        let down = out.change(&mut a, key, true, true).unwrap();
        assert_eq!(unsafe { down.Anonymous.ki }.dwExtraInfo, INJECTED);
        assert!(out.change(&mut b, key, true, true).is_none());
        let down = out.change(&mut a, button, true, true).unwrap();
        assert_eq!(unsafe { down.Anonymous.mi }.dwExtraInfo, INJECTED);
        let mut batch = Vec::new();
        release(&mut out, &mut a, &mut batch);
        assert_eq!(batch.len(), 1);
        assert_eq!(unsafe { batch[0].Anonymous.mi }.dwFlags, MOUSEEVENTF_LEFTUP);
        release(&mut out, &mut b, &mut batch);
        assert_eq!(batch.len(), 2);
        let up = unsafe { batch[1].Anonymous.ki };
        assert!(up.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(out.held.is_empty());
    }

    #[test]
    fn sessions_share_a_keyboard_but_only_release_their_own_controls() {
        let mut out = output();
        let mut a = HashSet::new();
        let mut b = HashSet::new();
        let ctrl = Control::Key(keymap::lookup("ControlRight").unwrap());
        let button = Control::Button(MouseButton::Back);
        assert_eq!(read(&out), None);
        for own in [&mut a, &mut b] {
            assert!(out.change(own, ctrl, true, true).is_none());
        }
        assert!(out.change(&mut b, ctrl, true, true).is_none()); // 自动重复不是另一个按下
        assert!(out.change(&mut a, button, true, true).is_none());
        assert_eq!(&read(&out).unwrap()[..2], &[1, 16]);
        assert_eq!(&read(&out).unwrap()[..2], &[3, 8]);
        let mut batch = Vec::new();
        let mouse_up = read_next(&out);
        release(&mut out, &mut a, &mut batch);
        assert_eq!(&mouse_up.join().unwrap()[..2], &[3, 0]);
        assert_eq!(read(&out), None);
        assert!(out.change(&mut a, ctrl, false, false).is_none());
        // 中间开启了防窥，原先 USB 按下的键仍在 USB 上松开。
        let ctrl_up = read_next(&out);
        assert!(out.change(&mut b, ctrl, false, false).is_none());
        assert_eq!(&ctrl_up.join().unwrap()[..2], &[1, 0]);
        assert!(out.held.is_empty() && batch.is_empty());
    }

    #[test]
    fn stalled_release_uses_tagged_key_up_and_never_replays_the_backlog() {
        let mut out = output();
        let device = out.device().unwrap().clone();
        let mut a = HashSet::new();
        let mut b = HashSet::new();
        let key = Control::Key(keymap::lookup("KeyA").unwrap());
        let left = Control::Button(MouseButton::Left);
        assert_eq!(read(&out), None);
        assert!(out.change(&mut a, key, true, true).is_none());
        assert!(out.change(&mut b, key, true, true).is_none());
        assert!(out.change(&mut b, left, true, true).is_none());
        assert_eq!(read(&out).unwrap()[0], 1);
        assert_eq!(&read(&out).unwrap()[..2], &[3, 1]);

        // 设备仍就绪，但 Windows 不再提交读请求，积压的移动和松开都不能晚些时候重放。
        assert!(device.move_relative(1, 2));
        assert!(device.is_ready());
        assert!(out.change(&mut a, key, false, true).is_none());
        let up = out.change(&mut b, key, false, true).unwrap();
        let ki = unsafe { up.Anonymous.ki };
        assert!(ki.dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(ki.dwExtraInfo, INJECTED);
        assert!(out.device().is_none());
        assert_eq!(poll(&device), None);
        let up = out.change(&mut b, left, false, true).unwrap();
        assert_eq!(unsafe { up.Anonymous.mi }.dwFlags, MOUSEEVENTF_LEFTUP);
        // 即使旧读端恢复，新输入仍只走兼容路径。
        assert!(device.is_ready());
        assert!(out.change(&mut a, key, true, true).is_some());
        assert!(out.change(&mut a, key, false, true).is_some());
        assert_eq!(poll(&device), None);
        assert!(out.held.is_empty());
    }

    #[test]
    fn privacy_usb_prefers_ready_hid_and_releases_on_the_original_path() {
        let mut out = output();
        let mut own = HashSet::new();
        let key = Control::Key(keymap::lookup("KeyA").unwrap());
        let button = Control::Button(MouseButton::Left);
        // 未就绪，屏保仍拦截本机输入。
        assert!(out.change(&mut own, key, true, false).is_some());
        assert_eq!(read(&out), None);
        assert!(out.device().unwrap().is_ready());
        // 改用 USB 后，之前的软件按键仍在原路松开；新按键、鼠标不重复发 SendInput。
        assert!(out.change(&mut own, key, false, true).is_some());
        assert!(out.change(&mut own, key, true, true).is_none());
        assert!(out.change(&mut own, button, true, true).is_none());
        assert_eq!(read(&out).unwrap()[0], 1);
        assert_eq!(&read(&out).unwrap()[..2], &[3, 1]);
        out.device()
            .unwrap()
            .device()
            .device()
            .on_link(LinkEvent::Disconnected);
        assert!(!out.device().unwrap().is_ready());
        let mut batch = Vec::new();
        release(&mut out, &mut own, &mut batch);
        assert_eq!(batch.len(), 2);
        assert!(own.is_empty() && out.held.is_empty());
    }

    #[test]
    fn startup_privacy_and_device_loss_keep_the_fallback_tag_and_key_up() {
        let mut out = output();
        let mut own = HashSet::new();
        let key = Control::Key(keymap::lookup("NumpadEnter").unwrap());
        let down = out.change(&mut own, key, true, true).unwrap(); // 还没有中断读
        assert_eq!(down.r#type, INPUT_KEYBOARD);
        let ki = unsafe { down.Anonymous.ki };
        assert_eq!((ki.wScan, ki.dwExtraInfo), (0x1c, INJECTED));
        assert!(ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert_eq!(read(&out), None);
        let up = out.change(&mut own, key, false, true).unwrap(); // 插好后仍在原路松开
        assert!(unsafe { up.Anonymous.ki }.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(out.change(&mut own, key, true, false).is_some()); // 防窥
        assert!(out.change(&mut own, key, false, true).is_some());
        assert_eq!(read(&out), None);
        assert!(out.change(&mut own, key, true, true).is_none());
        assert_eq!(read(&out).unwrap()[0], 1);
        out.device()
            .unwrap()
            .device()
            .device()
            .on_link(LinkEvent::Reset);
        assert_eq!(read(&out), None);
        assert!(out.change(&mut own, key, false, true).is_some());
        assert!(out.held.is_empty());
        assert!(!usb::allowed(false));
    }
}
