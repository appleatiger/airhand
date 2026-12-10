//! Windows `SendInput` 注入。
//!
//! 注入在一个专用线程上进行：`SendInput` 只对调用线程所在的桌面有效，这个线程每次注入前都切到当前的输入桌面
//!（UAC 确认框、锁屏所在的安全桌面也一样，见 [`crate::host::desktop`]）。所有会话共用这个线程，事件按顺序注入。

use std::collections::HashSet;
use std::sync::LazyLock;
use std::sync::mpsc;

use airhand_proto::session::{DisplayInfo, InputEvent, MouseButton};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_CAPITAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use super::keymap::{self, Key};

/// 注入的每个事件都带着的记号（`dwExtraInfo`）：防窥模式挡住本机键盘鼠标时，只放过带着它的注入输入
/// （见 `host::virtual_display` 的 `block`）。别的程序也能注入输入（屏幕键盘、按键精灵），只看"是不是注入的"不够
pub(crate) const INJECTED: usize = 0x4169_7248; // "AirH"

#[derive(Default)]
pub struct WinInjector {
    keys: HashSet<Key>,
    buttons: HashSet<MouseButton>,
    batch: Vec<INPUT>,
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

fn key_input(k: Key, down: bool) -> INPUT {
    let up = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    match k {
        Key::Scan(sc, ext) => {
            let ext = if ext {
                KEYEVENTF_EXTENDEDKEY
            } else {
                KEYBD_EVENT_FLAGS(0)
            };
            keybd(0, sc, KEYEVENTF_SCANCODE | ext | up)
        }
        Key::Vk(vk) => keybd(vk, 0, up),
    }
}

fn button_flags(b: MouseButton, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (b, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
        // 不会用到：不认识的按钮不注入（见 handle）
        (MouseButton::Unknown(_), _) => (MOUSE_EVENT_FLAGS(0), 0),
    }
}

/// 把显示器内的归一化坐标换算为 SendInput 使用的虚拟桌面绝对坐标（0..=65535）。
fn to_absolute(d: &DisplayInfo, x: f32, y: f32) -> (i32, i32) {
    let (vx, vy, vw, vh) = crate::host::dpi_aware(|| unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    });
    let px = d.x as f64 + x.clamp(0.0, 1.0) as f64 * (d.width.max(1) - 1) as f64;
    let py = d.y as f64 + y.clamp(0.0, 1.0) as f64 * (d.height.max(1) - 1) as f64;
    let nx = ((px - vx as f64) * 65535.0 / (vw - 1) as f64).round() as i32;
    let ny = ((py - vy as f64) * 65535.0 / (vh - 1) as f64).round() as i32;
    (nx.clamp(0, 65535), ny.clamp(0, 65535))
}

impl WinInjector {
    pub fn handle(&mut self, events: &[InputEvent], display: &DisplayInfo) {
        self.batch.clear();
        for ev in events {
            match ev {
                InputEvent::MouseMove { x, y, .. } => {
                    let (nx, ny) = to_absolute(display, *x, *y);
                    self.batch.push(mouse(
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        nx,
                        ny,
                        0,
                    ));
                }
                // 相对移动：和真鼠标一样注入（游戏读原始输入或者光标的位移都对得上），
                // 光标的移动按系统的指针速度 / 加速设置走
                InputEvent::MouseDelta { dx, dy } => {
                    self.batch.push(mouse(MOUSEEVENTF_MOVE, *dx, *dy, 0));
                }
                InputEvent::MouseButton { button, down } => {
                    // 不认识的按钮（对方版本新增的）HostStreams 已经滤掉了，这里再防一手
                    if !button.is_known() {
                        continue;
                    }
                    if *down {
                        self.buttons.insert(*button);
                    } else {
                        self.buttons.remove(button);
                    }
                    let (f, data) = button_flags(*button, *down);
                    self.batch.push(mouse(f, 0, 0, data));
                }
                InputEvent::Wheel { dx, dy } => {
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
                    // 诊断用：控制端到底有没有把 Caps Lock 那一下转过来（见 `set_caps`）
                    if code == "CapsLock" {
                        crate::host::virtual_display::note(format!(
                            "key: CapsLock down={down} (host now {})",
                            caps_lock()
                        ));
                    }
                    let Some(k) = keymap::lookup(code) else {
                        continue;
                    };
                    if *down {
                        self.keys.insert(k);
                    } else if !self.keys.remove(&k) {
                        // 没按下过的键不发送抬起，避免干扰本地用户
                        continue;
                    }
                    self.batch.push(key_input(k, *down));
                }
                // Caps Lock 现在开着没有要在注入线程上读（只有它在输入桌面上，见 [`INJECTOR`]），
                // 所以攒着的先发出去：这个事件和它后面的事件之间不能插队
                InputEvent::Locks { caps } => {
                    self.flush();
                    send(Job::Caps { on: *caps });
                }
                InputEvent::Text { text } => {
                    for unit in text.encode_utf16() {
                        self.batch.push(keybd(0, unit, KEYEVENTF_UNICODE));
                        self.batch
                            .push(keybd(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                    }
                }
                InputEvent::ReleaseAll => self.push_release_all(),
                // 桌面被控端不声明触摸和系统操作（HostHello），控制端不会发；手柄由会话交给虚拟手柄（见 gamepad），不到这里
                InputEvent::Touch { .. }
                | InputEvent::System { .. }
                | InputEvent::Gamepad { .. }
                | InputEvent::GamepadRemoved { .. } => {}
            }
        }
        self.flush();
    }

    fn push_release_all(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.batch.push(key_input(k, false));
        }
        for b in std::mem::take(&mut self.buttons) {
            let (f, data) = button_flags(b, false);
            self.batch.push(mouse(f, 0, 0, data));
        }
    }

    pub fn release_all(&mut self) {
        self.batch.clear();
        self.push_release_all();
        self.flush();
    }

    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        send(Job::Input(std::mem::take(&mut self.batch)));
    }
}

/// 交给注入线程的活。每件事都在那个线程上做：`SendInput` 和读锁定键的状态都只对调用线程所在的桌面有效
/// （见 [`crate::host::desktop`]）
enum Job {
    Input(Vec<INPUT>),
    /// 把 Caps Lock 调成 `on`（[`InputEvent::Locks`]）
    Caps {
        on: bool,
    },
}

fn send(job: Job) {
    let _ = INJECTOR.send(job);
}

/// 注入线程（第一次使用时启动，随进程退出）
static INJECTOR: LazyLock<mpsc::Sender<Job>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("airhand-input".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                crate::host::desktop::follow();
                match job {
                    Job::Input(batch) => {
                        crate::host::dpi_aware(|| unsafe {
                            SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
                        });
                    }
                    Job::Caps { on } => set_caps(on),
                }
            }
        })
        .expect("spawn input thread");
    tx
});

/// 把 Caps Lock 调成 `on`：已经是就不动，不是就注入一下真键盘的 Caps Lock——和真按一下一样，全局状态跟着翻，
/// 被控端键盘上的灯也变。控制端的 Caps Lock 和这里的本来就互不相干（见 [`InputEvent::Locks`]）。
/// 同时有几个控制端时以最后说的为准：各自的 Caps Lock 不一样时，谁在打字就按谁的
fn set_caps(on: bool) {
    // 调用它的注入线程刚切到输入桌面（见 [`INJECTOR`]）：读到的就是这个桌面的状态——
    // 锁屏、UAC 确认框在另一个桌面上，那边的 Caps Lock 也是它自己的。
    // 注入过的状态 `caps_lock()` 读不准，所以只拿它打底（见 [`CAPS_SHADOW`]）
    let mut shadow = CAPS_SHADOW.lock().unwrap_or_else(|e| e.into_inner());
    let current = *shadow.get_or_insert_with(caps_lock);
    if current == on {
        crate::host::virtual_display::note(format!(
            "caps: want={on}, already {current}, nothing to do"
        ));
        return;
    }
    let Some(caps) = keymap::lookup("CapsLock") else {
        return;
    };
    let batch = [key_input(caps, true), key_input(caps, false)];
    unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) };
    *shadow = Some(on);
    crate::host::virtual_display::note(format!(
        "caps: want={on}, was {current}, toggled (now {})",
        shadow.unwrap_or(on)
    ));
}

/// 这个桌面的 Caps Lock 现在开着没有
fn caps_lock() -> bool {
    // GetAsyncKeyState 而不是 GetKeyState：注入线程没有消息循环，GetKeyState 只反映它最后一次取消息时的样子。
    // 最低位是锁定键的开关状态
    unsafe { (GetAsyncKeyState(VK_CAPITAL.0 as i32) & 1) != 0 }
}

/// 自己记着 Caps Lock 该是什么状态。
///
/// `caps_lock()` 对**注入**的 Caps Lock 不可靠：实测（2026-12-10 的 agent.log）每次都是
/// `want=true, was false, toggled -> true`——注入明明生效了（远端打字大小写确实翻了），读回来还是 false。
/// 拿它判断"是不是已经一样"，就会每次按键都再翻一遍，表现出来的就是大小写交替。
///
/// 所以第一次用读到的值打底，之后只信自己翻过的那几下（本机用户自己按 Caps Lock 时会对不上，
/// 控制端每次按 Caps Lock 都会重新对齐一次）
static CAPS_SHADOW: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// 真的翻本机的 Caps Lock（跑完恢复原来的样子）：`cargo test --lib caps -- --ignored`
    #[test]
    #[ignore]
    fn caps_lock_changes_only_when_it_is_different() {
        // 和注入线程一样，先切到输入桌面再读
        crate::host::desktop::follow();
        let before = caps_lock();
        // 已经是这样：什么也不做
        set_caps(before);
        assert_eq!(caps_lock(), before);
        set_caps(!before);
        assert_eq!(wait_caps(!before), !before, "应该翻过来");
        set_caps(!before);
        assert_eq!(caps_lock(), !before, "已经是对的了，不该再翻");
        set_caps(before);
        assert_eq!(wait_caps(before), before, "应该翻回去");
    }

    /// 等 Caps Lock 变成 `want`：注入的按键不一定是 SendInput 返回前就处理完的
    fn wait_caps(want: bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if caps_lock() == want {
                return want;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        caps_lock()
    }
}
