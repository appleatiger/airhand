//! 管理虚拟显示器的线程（Windows）：每一轮看一眼现在的样子，按 [`Plan`] 走一步（见 `super::plan`）。
//!
//! 有会话的时候第一个会话加入时启动，进程退出时（[`super::shutdown`]）恢复原样再结束。改显示设置、启用停用设备
//! 都要几百毫秒到几秒，放在自己的线程上，不挡会话的任务；改完了告诉会话（`Hub::displays`），
//! 会话马上重新列出显示器，不等定时检查。

use std::time::{Duration, Instant};

use tracing::{info, warn};

use super::block::Blocker;
use super::plan::{Plan, Step, Wants};
use super::{HUB, Mode, device, displays_changed as bump, fail, topology};
use crate::host::desktop;

/// 有事的时候多久看一次（启用之后等它出来、改完设置之后看结果）
const BUSY: Duration = Duration::from_millis(500);
/// 有会话的时候多久看一次（发现显示器关了电源）
const WATCH: Duration = Duration::from_secs(1);
/// 没事的时候多久看一次（有会话加入、开关防窥都会马上叫醒它）
const IDLE: Duration = Duration::from_secs(30);
/// 启用之后这么久虚拟显示器还没出来，防窥就算失败
const APPEAR: Duration = Duration::from_secs(15);
/// 查不到显示设置时，先这么多次每 [`BUSY`] 再看一次，之后每 5 秒
const LOOK_TRIES: u32 = 10;
/// 连着这么多轮都要"只留虚拟显示器"（改不成，或者改完了又被放回去），防窥就算失败
const MAX_FAILURES: u32 = 4;
/// 补屏：启用着、Windows 却一直没把它认出来超过这么久，就停用再启用一次（见 [`Step::Wait`] 那里）
const REARM_AFTER: Duration = Duration::from_secs(10);
/// 两次"停用再启用"之间至少隔这么久：Windows 处理显示设置要几秒，连着做只会更糟
const REARM_GAP: Duration = Duration::from_secs(30);
/// 启用失败之后隔这么久再试：别每 [`BUSY`] 敲一次 SetupAPI
const ENABLE_RETRY: Duration = Duration::from_secs(3);

pub(super) fn spawn() {
    let started = std::thread::Builder::new()
        .name("airhand-virtual-display".into())
        .spawn(|| {
            // 线程 panic 之后 `running` 会一直是 true、再也不会有人起来干活（会话只能干等），
            // 所以在这里接着：记一笔，把标志放掉，下一次会话加入时重新起一个
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                super::note("manager panicked, clearing the running flag");
                let mut w = HUB.wants.lock().unwrap_or_else(|e| e.into_inner());
                w.running = false;
                w.stopping = false;
            }
        });
    if let Err(e) = started {
        warn!("can't start the virtual display manager: {e}");
        super::note(format!("can't start the manager thread: {e}"));
        let mut w = HUB.wants.lock().unwrap();
        w.running = false;
    }
}

fn run() {
    info!("virtual display manager started");
    super::note("manager started");
    let mut plan = Plan::new(device::was_isolated());
    let mut blocker: Option<Blocker> = None;
    let mut enabled_at: Option<Instant> = None;
    // 上次"停用再启用"的时刻（见 [`REARM_GAP`]）
    let mut rearmed_at: Option<Instant> = None;
    // 启用失败过：在这之前不再试（见 [`ENABLE_RETRY`]）
    let mut enable_retry_at: Option<Instant> = None;
    let mut failures = 0u32;
    // 连着几次查不到显示设置了
    let mut look_failures = 0u32;
    // 最近看到的本机主显示器的分辨率：虚拟显示器用一样的
    let mut mode = Mode::default();
    // 这次启用之后已经把虚拟显示器换成了 `mode`
    let mut mode_set = false;
    loop {
        let now = Instant::now();
        let (wants, stopping) = {
            let mut w = HUB.wants.lock().unwrap();
            w.beat = Some(now);
            let wants = Wants {
                privacy: w.privacy(now),
                extend: w.extending(),
                sessions: w.sessions(now),
            };
            (wants, w.stopping)
        };
        // 要退出了：什么都不要了，恢复原样
        let wants = if stopping { Wants::default() } else { wants };
        if wants.privacy && blocker.is_none() {
            blocker = Some(Blocker::start());
        } else if !wants.privacy {
            blocker = None;
        }
        desktop::follow();
        let facts = device::enabled().and_then(topology::facts);
        let facts = match facts {
            Ok(f) => {
                look_failures = 0;
                f
            }
            Err(e) => {
                look_failures += 1;
                if look_failures == 1 || look_failures.is_multiple_of(LOOK_TRIES) {
                    warn!("can't look at the displays: {e:#}");
                }
                // 设备没了（例如刚在卸载时删掉了）：不再管了，下一个会话加入时重新看能不能用
                if stopping || !device::usable() {
                    break;
                }
                // 插拔显示器的那一下常常查不到（实测拔掉 HDMI 时 `ERROR_GEN_FAILURE`），马上就好：很快再看，
                // 不然补屏要晚好几秒。一直查不到就慢下来
                wait(if look_failures < LOOK_TRIES {
                    BUSY
                } else {
                    Duration::from_secs(5)
                });
                continue;
            }
        };
        if facts.physical_active
            && !plan.isolated
            && let Some(m) = topology::primary_mode()
        {
            mode = m;
        }
        let step = plan.step(wants, &facts, now);
        // 扩展屏默认用 1080p，避免直接把 4K 主屏的分辨率搬到手机上
        let target = if wants.extend { Mode::default() } else { mode };
        let mut busy = true;
        match step {
            Step::Idle => {
                busy = false;
                failures = 0;
                if facts.virtual_active && !mode_set && (!facts.physical_active || facts.extended) {
                    match topology::apply_mode(target) {
                        Ok(true) => mode_set = true,
                        Ok(false) => {}
                        Err(e) => {
                            info!("{e:#}");
                            mode_set = true;
                        }
                    }
                }
            }
            Step::Wait => {
                // 不是这里启用的（进程启动之前就启用着）：从现在算起
                let since = *enabled_at.get_or_insert(now);
                if wants.privacy && now.duration_since(since) > APPEAR {
                    // 看得出是没出来，还是出来了没认出来（#50）
                    info!("displays: {}", topology::describe());
                    fail("the virtual display didn't show up".into());
                } else if !wants.privacy && !wants.extend && now.duration_since(since) > REARM_AFTER
                {
                    // 补屏：设备"启用着"，Windows 却一直没把显示器挂回桌面。断开之后再连时见过这种：
                    // 设备管理器里是启用状态，桌面上就是没有这块显示器，会话只能一直报"没有显示器"。
                    // 停用再启用一次（和人在设备管理器里点禁用/启用一样），隔 [`REARM_GAP`] 才做一次
                    if rearmed_at.is_none_or(|t| now.duration_since(t) >= REARM_GAP) {
                        warn!(
                            "the virtual display is enabled but Windows never brought it back, cycling the device"
                        );
                        super::note(format!(
                            "wait: enabled but nothing attached after {:?}, cycling the device",
                            now.duration_since(since)
                        ));
                        rearmed_at = Some(now);
                        if let Err(e) = device::set_enabled(false) {
                            warn!("{e:#}");
                            super::note(format!("rearm: disable failed: {e:#}"));
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        match device::set_enabled(true) {
                            Ok(()) => {
                                enabled_at = Some(Instant::now());
                                mode_set = false;
                                super::note("rearm: enabled again");
                                bump();
                            }
                            Err(e) => {
                                warn!("{e:#}");
                                super::note(format!("rearm: enable failed: {e:#}"));
                                enable_retry_at = Some(Instant::now() + ENABLE_RETRY);
                            }
                        }
                    }
                }
            }
            Step::Enable => {
                if enable_retry_at.is_some_and(|t| now < t) {
                    // 刚启用失败过：等一会儿再试，别每 [`BUSY`] 敲一次 SetupAPI
                    busy = false;
                } else {
                    info!(?target, "enabling the virtual display");
                    super::note(format!("enable: mode {target:?}"));
                    if let Err(e) = device::write_settings(target) {
                        warn!("{e:#}");
                        super::note(format!("enable: can't write the settings: {e:#}"));
                    }
                    match device::set_enabled(true) {
                        Ok(()) => {
                            enabled_at = Some(now);
                            mode_set = false;
                            enable_retry_at = None;
                            super::note("enable: ok, waiting for Windows to attach it");
                            bump();
                        }
                        Err(e) => {
                            warn!("{e:#}");
                            super::note(format!("enable: failed: {e:#}"));
                            enable_retry_at = Some(now + ENABLE_RETRY);
                            if wants.privacy {
                                fail(crate::host::capture::wire_detail(&e));
                            } else if wants.extend {
                                super::fail_extension();
                            }
                        }
                    }
                }
            }
            Step::Disable => {
                if wants.extend {
                    // 本机屏已不在桌面，交回补屏逻辑，避免扩展反复启用设备
                    super::fail_extension();
                }
                info!("disabling the virtual display");
                match device::set_enabled(false) {
                    Ok(()) => {
                        enabled_at = None;
                        bump();
                    }
                    Err(e) => {
                        warn!("{e:#}, trying again in a moment");
                        plan.disable_failed(Instant::now());
                    }
                }
            }
            // 停用刚失败过：等着再试（要退出了也等：不然虚拟显示器就留在桌面上了）
            Step::Backoff => {}
            Step::Extend => {
                // Windows 可能记着“复制”或“断开此显示器”，不能只看驱动是否已启用
                match topology::extend(target) {
                    Ok(()) => {
                        mode_set = false;
                        bump();
                    }
                    Err(e) => warn!("can't extend the desktop: {e:#}"),
                }
            }
            Step::Isolate => {
                info!("privacy mode: only the virtual display stays on the desktop");
                // 先记下来：改到一半进程没了，下次启动按它恢复
                device::set_isolated(true);
                // 连着好几次都没改成（报错，或者改完了 Windows 又把本机的显示器放回了桌面）：算失败
                failures += 1;
                let r = topology::isolate();
                if r.is_ok() {
                    plan.isolated = true;
                    mode_set = false;
                    bump();
                }
                if let Err(e) = &r {
                    warn!("{e:#}");
                }
                // 改成了的这一次先不算：下一轮看它留没留住
                let give_up = match &r {
                    Err(_) => failures >= MAX_FAILURES,
                    Ok(()) => failures > MAX_FAILURES,
                };
                if give_up {
                    info!("displays: {}", topology::describe());
                    fail(match r {
                        Err(e) => crate::host::capture::wire_detail(&e),
                        Ok(()) => "Windows keeps putting the local displays back".into(),
                    });
                }
            }
            Step::Prune => {
                // 不记进注册表（不是防窥）：进程意外退出之后停用虚拟显示器就够了，Windows 记着的设置没动过
                info!(
                    "the local display was unplugged but is still on the desktop, leaving only the virtual display"
                );
                match topology::isolate() {
                    Ok(()) => {
                        mode_set = false;
                        bump();
                    }
                    Err(e) => warn!("{e:#}"),
                }
            }
            Step::Restore => {
                info!("restoring the local displays");
                if let Err(e) = topology::restore() {
                    // 没关系：停用虚拟显示器的时候 Windows 已经把本机的显示器放回去了
                    info!("{e:#}");
                }
                plan.isolated = false;
                device::set_isolated(false);
                bump();
            }
        }
        // 只留着虚拟显示器、本机的显示器都撤下了，才算开着
        {
            let mut w = HUB.wants.lock().unwrap();
            let on = plan.isolated && step == Step::Idle && w.privacy(now);
            if w.on != on {
                w.on = on;
                if on {
                    info!("privacy mode is on");
                }
            }
            super::publish(&w);
            if stopping && step == Step::Idle {
                break;
            }
        }
        let period = if busy {
            BUSY
        } else if wants.privacy || wants.sessions || facts.enabled {
            WATCH
        } else {
            IDLE
        };
        wait(period);
    }
    drop(blocker);
    let mut w = HUB.wants.lock().unwrap();
    w.running = false;
    w.on = false;
    w.usable = device::usable();
    super::publish(&w);
    HUB.wake.notify_all();
    info!("virtual display manager stopped");
}

/// 等 `period`，有人叫醒（会话加入、离开，开关防窥，要退出了）就提前回来
fn wait(period: Duration) {
    let mut w = HUB.wants.lock().unwrap();
    if w.stopping {
        // 要退出了：只差恢复原样那几步，不等太久（出了错也不空转）
        drop(w);
        std::thread::sleep(Duration::from_millis(200));
        return;
    }
    if !w.poked {
        w = HUB
            .wake
            .wait_timeout_while(w, period, |w| !w.poked && !w.stopping)
            .unwrap()
            .0;
    }
    w.poked = false;
}

/// 进程启动时、卸载时：上次没恢复的恢复掉（停用虚拟显示器；撤下过本机的显示器的话按 Windows 记着的设置恢复）
pub(super) fn recover() {
    desktop::follow();
    match device::enabled() {
        Ok(true) => {
            info!("the virtual display was left enabled, disabling it");
            if let Err(e) = device::set_enabled(false) {
                warn!("{e:#}");
            }
        }
        Ok(false) => {}
        Err(e) => warn!("{e:#}"),
    }
    if device::was_isolated() {
        info!("the local displays were left off by privacy mode, restoring them");
        if let Err(e) = topology::restore() {
            warn!("{e:#}");
        }
        device::set_isolated(false);
    }
}
